//! Safe native macOS drag-and-drop bridge (`NSDraggingDestination` on `WinitView`).
//!
//! Why this exists:
//! `winit 0.30.13`'s macOS `WinitWindowDelegate` registers `NSFilenamesPboardType` on
//! `NSWindow` and implements `draggingEntered:` returning `bool` (1-byte) instead of
//! AppKit's 64-bit `NSDragOperation` (`NSUInteger`), performs an unchecked
//! `Retained::cast::<NSArray<NSString>>` on deprecated `NSFilenamesPboardType`, and
//! synchronously invokes `winit`'s `EventHandler` inside AppKit's CoreDrag tracking loop.
//! On modern macOS this causes immediate crashes (`SIGABRT` / `EXC_BAD_ACCESS`) as soon
//! as a user drags an `.mp3` (or other file) over the BeatCheck window.
//!
//! Fix:
//! 1. Unregister dragged types on the `NSWindow` so `WinitWindowDelegate`'s buggy
//!    drag methods are never invoked by AppKit.
//! 2. Attach spec-compliant `NSDraggingDestination` methods (`draggingEntered:`,
//!    `draggingUpdated:`, `draggingExited:`, `draggingEnded:`, `prepareForDragOperation:`,
//!    `performDragOperation:`, `wantsPeriodicDraggingUpdates`) directly onto `WinitView`
//!    (`contentView`) via `class_replaceMethod` with exact AppKit ABI return types
//!    (`usize` for `NSDragOperation`, platform `ObjcBool` for `BOOL`).
//! 3. Read dragged files via the modern, non-deprecated `NSPasteboardTypeFileURL`
//!    (`public.file-url`) + `NSURL::filePathURL` API (resolving `file:///.file/id=...`
//!    Finder file reference URLs cleanly), inside an Objective-C autorelease pool with
//!    full null checks and `catch_unwind` guards.
//! 4. Deliver hover/drop state via a lock-protected queue + `egui::Context::request_repaint()`,
//!    never re-entering `winit`'s event handler synchronously.

use std::path::PathBuf;

/// Snapshot of current native macOS drag-and-drop state for the frame.
#[derive(Debug, Default)]
pub struct MacDropEvents {
    pub hovered_files: Vec<PathBuf>,
    pub dropped_files: Vec<PathBuf>,
}

#[cfg(target_os = "macos")]
mod imp {
    use super::MacDropEvents;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::{c_char, c_void, CStr};
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::path::PathBuf;
    use std::sync::{Mutex, OnceLock};

    // Apple `<objc/objc.h>`: BOOL is `_Bool` (`bool`, encoding `B`) on arm64,
    // and `signed char` (`i8`, encoding `c`) on x86_64.
    #[cfg(target_arch = "aarch64")]
    type ObjcBool = bool;
    #[cfg(not(target_arch = "aarch64"))]
    type ObjcBool = i8;

    #[cfg(target_arch = "aarch64")]
    const OBJC_YES: ObjcBool = true;
    #[cfg(not(target_arch = "aarch64"))]
    const OBJC_YES: ObjcBool = 1;

    #[cfg(target_arch = "aarch64")]
    const OBJC_NO: ObjcBool = false;
    #[cfg(not(target_arch = "aarch64"))]
    const OBJC_NO: ObjcBool = 0;

    #[cfg(target_arch = "aarch64")]
    const BOOL_ENC_ARG0: *const c_char = c"B@:".as_ptr();
    #[cfg(not(target_arch = "aarch64"))]
    const BOOL_ENC_ARG0: *const c_char = c"c@:".as_ptr();

    #[cfg(target_arch = "aarch64")]
    const BOOL_ENC_ARG1: *const c_char = c"B@:@".as_ptr();
    #[cfg(not(target_arch = "aarch64"))]
    const BOOL_ENC_ARG1: *const c_char = c"c@:@".as_ptr();

    // `NSDragOperation`: `NSUInteger` (64-bit unsigned on both arm64 and x86_64).
    const NS_DRAG_OPERATION_NONE: usize = 0;
    const NS_DRAG_OPERATION_COPY: usize = 1;
    const NS_DRAG_OPERATION_GENERIC: usize = 4;

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> *mut c_void;
        fn object_getClass(obj: *mut c_void) -> *mut c_void;
        fn sel_registerName(name: *const c_char) -> *const c_void;
        fn class_replaceMethod(
            cls: *mut c_void,
            name: *const c_void,
            imp: *const c_void,
            types: *const c_char,
        ) -> *const c_void;
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
        fn objc_msgSend();
    }

    struct AutoreleasePoolGuard(*mut c_void);

    impl AutoreleasePoolGuard {
        #[inline]
        unsafe fn new() -> Self {
            Self(objc_autoreleasePoolPush())
        }
    }

    impl Drop for AutoreleasePoolGuard {
        #[inline]
        fn drop(&mut self) {
            unsafe {
                objc_autoreleasePoolPop(self.0);
            }
        }
    }

    #[derive(Default)]
    struct SharedDropState {
        egui_ctx: Option<egui::Context>,
        hovered_files: Vec<PathBuf>,
        dropped_files: Vec<PathBuf>,
    }

    static DROP_STATE: OnceLock<Mutex<SharedDropState>> = OnceLock::new();

    fn shared_state() -> &'static Mutex<SharedDropState> {
        DROP_STATE.get_or_init(|| Mutex::new(SharedDropState::default()))
    }

    #[inline]
    unsafe fn msg_send_0(obj: *mut c_void, sel: *const c_void) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> *mut c_void =
            std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend);
        f(obj, sel)
    }

    #[inline]
    unsafe fn msg_send_0_void(obj: *mut c_void, sel: *const c_void) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) =
            std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend);
        f(obj, sel);
    }

    #[inline]
    unsafe fn msg_send_0_usize(obj: *mut c_void, sel: *const c_void) -> usize {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> usize =
            std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend);
        f(obj, sel)
    }

    #[inline]
    unsafe fn msg_send_0_cstr(obj: *mut c_void, sel: *const c_void) -> *const c_char {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void) -> *const c_char =
            std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend);
        f(obj, sel)
    }

    #[inline]
    unsafe fn msg_send_1_ptr(
        obj: *mut c_void,
        sel: *const c_void,
        arg1: *const c_void,
    ) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void) -> *mut c_void =
            std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend);
        f(obj, sel, arg1)
    }

    #[inline]
    unsafe fn msg_send_1_void(obj: *mut c_void, sel: *const c_void, arg1: *mut c_void) {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, *mut c_void) =
            std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend);
        f(obj, sel, arg1);
    }

    #[inline]
    unsafe fn msg_send_1_usize(
        obj: *mut c_void,
        sel: *const c_void,
        arg1: usize,
    ) -> *mut c_void {
        let f: unsafe extern "C" fn(*mut c_void, *const c_void, usize) -> *mut c_void =
            std::mem::transmute::<unsafe extern "C" fn(), _>(objc_msgSend);
        f(obj, sel, arg1)
    }

    #[inline]
    unsafe fn nsstring_from_cstr(s: &'static CStr) -> *mut c_void {
        let cls = objc_getClass(c"NSString".as_ptr());
        if cls.is_null() {
            return std::ptr::null_mut();
        }
        let sel = sel_registerName(c"stringWithUTF8String:".as_ptr());
        msg_send_1_ptr(cls, sel, s.as_ptr().cast())
    }

    /// Selects an accepted `NSDragOperation` intersected with the drag source's mask.
    unsafe fn accepted_drag_operation(sender: *mut c_void) -> usize {
        if sender.is_null() {
            return NS_DRAG_OPERATION_NONE;
        }
        let mask = msg_send_0_usize(
            sender,
            sel_registerName(c"draggingSourceOperationMask".as_ptr()),
        );
        if (mask & NS_DRAG_OPERATION_COPY) != 0 {
            NS_DRAG_OPERATION_COPY
        } else if (mask & NS_DRAG_OPERATION_GENERIC) != 0 {
            NS_DRAG_OPERATION_GENERIC
        } else {
            NS_DRAG_OPERATION_NONE
        }
    }

    /// Safely extracts POSIX file paths from `id<NSDraggingInfo>` using modern
    /// `NSPasteboardTypeFileURL` (`public.file-url`) and `NSURL::filePathURL`.
    unsafe fn extract_dragged_paths(sender: *mut c_void) -> Vec<PathBuf> {
        let _pool = AutoreleasePoolGuard::new();
        let mut paths = Vec::new();
        if sender.is_null() {
            return paths;
        }

        let pb = msg_send_0(sender, sel_registerName(c"draggingPasteboard".as_ptr()));
        if pb.is_null() {
            return paths;
        }

        let file_url_type = nsstring_from_cstr(c"public.file-url");
        if file_url_type.is_null() {
            return paths;
        }

        let items = msg_send_0(pb, sel_registerName(c"pasteboardItems".as_ptr()));
        if items.is_null() {
            return paths;
        }

        let nsurl_cls = objc_getClass(c"NSURL".as_ptr());
        if nsurl_cls.is_null() {
            return paths;
        }

        let sel_count = sel_registerName(c"count".as_ptr());
        let sel_object_at = sel_registerName(c"objectAtIndex:".as_ptr());
        let sel_string_for_type = sel_registerName(c"stringForType:".as_ptr());
        let sel_url_with_string = sel_registerName(c"URLWithString:".as_ptr());
        let sel_file_path_url = sel_registerName(c"filePathURL".as_ptr());
        let sel_path = sel_registerName(c"path".as_ptr());
        let sel_utf8 = sel_registerName(c"UTF8String".as_ptr());

        let count = msg_send_0_usize(items, sel_count);
        for i in 0..count {
            let item = msg_send_1_usize(items, sel_object_at, i);
            if item.is_null() {
                continue;
            }
            let url_str = msg_send_1_ptr(item, sel_string_for_type, file_url_type);
            if url_str.is_null() {
                continue;
            }
            let url = msg_send_1_ptr(nsurl_cls, sel_url_with_string, url_str);
            if url.is_null() {
                continue;
            }
            // Finder often supplies file reference URLs (`file:///.file/id=...`);
            // `filePathURL` resolves valid file URLs to standard POSIX paths and returns
            // `nil` for non-file or broken reference URLs.
            let resolved = msg_send_0(url, sel_file_path_url);
            if resolved.is_null() {
                continue;
            }
            let path_ns = msg_send_0(resolved, sel_path);
            if path_ns.is_null() {
                continue;
            }
            let utf8 = msg_send_0_cstr(path_ns, sel_utf8);
            if utf8.is_null() {
                continue;
            }
            let path_str = CStr::from_ptr(utf8).to_string_lossy();
            if !path_str.is_empty() {
                paths.push(PathBuf::from(path_str.as_ref()));
            }
        }

        paths
    }

    fn request_repaint_from_state(state: &SharedDropState) {
        if let Some(ctx) = &state.egui_ctx {
            ctx.request_repaint();
        }
    }

    fn clear_hovered_state() {
        if let Ok(mut st) = shared_state().lock() {
            if !st.hovered_files.is_empty() {
                st.hovered_files.clear();
                request_repaint_from_state(&st);
            }
        }
    }

    extern "C" fn wants_periodic_dragging_updates(
        _this: *mut c_void,
        _cmd: *const c_void,
    ) -> ObjcBool {
        OBJC_NO
    }

    extern "C" fn dragging_entered(
        _this: *mut c_void,
        _cmd: *const c_void,
        sender: *mut c_void,
    ) -> usize {
        catch_unwind(AssertUnwindSafe(|| unsafe {
            let op = accepted_drag_operation(sender);
            if op == NS_DRAG_OPERATION_NONE {
                clear_hovered_state();
                return NS_DRAG_OPERATION_NONE;
            }
            let paths = extract_dragged_paths(sender);
            if paths.is_empty() {
                clear_hovered_state();
                return NS_DRAG_OPERATION_NONE;
            }
            if let Ok(mut st) = shared_state().lock() {
                st.hovered_files = paths;
                request_repaint_from_state(&st);
            }
            op
        }))
        .unwrap_or(NS_DRAG_OPERATION_NONE)
    }

    extern "C" fn dragging_updated(
        _this: *mut c_void,
        _cmd: *const c_void,
        sender: *mut c_void,
    ) -> usize {
        catch_unwind(AssertUnwindSafe(|| unsafe {
            let op = accepted_drag_operation(sender);
            if op == NS_DRAG_OPERATION_NONE {
                clear_hovered_state();
                return NS_DRAG_OPERATION_NONE;
            }
            let has_hovered = shared_state()
                .lock()
                .map(|st| !st.hovered_files.is_empty())
                .unwrap_or(false);
            if has_hovered {
                return op;
            }
            let paths = extract_dragged_paths(sender);
            if paths.is_empty() {
                return NS_DRAG_OPERATION_NONE;
            }
            if let Ok(mut st) = shared_state().lock() {
                st.hovered_files = paths;
                request_repaint_from_state(&st);
            }
            op
        }))
        .unwrap_or(NS_DRAG_OPERATION_NONE)
    }

    extern "C" fn dragging_exited(
        _this: *mut c_void,
        _cmd: *const c_void,
        _sender: *mut c_void,
    ) {
        let _ = catch_unwind(AssertUnwindSafe(clear_hovered_state));
    }

    extern "C" fn dragging_ended(
        _this: *mut c_void,
        _cmd: *const c_void,
        _sender: *mut c_void,
    ) {
        let _ = catch_unwind(AssertUnwindSafe(clear_hovered_state));
    }

    extern "C" fn prepare_for_drag_operation(
        _this: *mut c_void,
        _cmd: *const c_void,
        sender: *mut c_void,
    ) -> ObjcBool {
        catch_unwind(AssertUnwindSafe(|| unsafe {
            let has_files = !extract_dragged_paths(sender).is_empty();
            if !has_files {
                clear_hovered_state();
                return OBJC_NO;
            }
            OBJC_YES
        }))
        .unwrap_or(OBJC_NO)
    }

    extern "C" fn perform_drag_operation(
        _this: *mut c_void,
        _cmd: *const c_void,
        sender: *mut c_void,
    ) -> ObjcBool {
        catch_unwind(AssertUnwindSafe(|| unsafe {
            let paths = extract_dragged_paths(sender);
            if let Ok(mut st) = shared_state().lock() {
                st.hovered_files.clear();
                if !paths.is_empty() {
                    st.dropped_files.extend(paths.iter().cloned());
                }
                request_repaint_from_state(&st);
            }
            if paths.is_empty() { OBJC_NO } else { OBJC_YES }
        }))
        .unwrap_or(OBJC_NO)
    }

    pub fn install(cc: &eframe::CreationContext<'_>) {
        if let Ok(mut st) = shared_state().lock() {
            st.egui_ctx = Some(cc.egui_ctx.clone());
        }

        let Ok(handle) = cc.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return;
        };
        let ns_view = appkit.ns_view.as_ptr();
        if ns_view.is_null() {
            return;
        }

        unsafe {
            let _pool = AutoreleasePoolGuard::new();

            // 1. Disable `NSWindow`-level drag registration so `winit`'s buggy
            //    `WinitWindowDelegate` drag callbacks are never invoked.
            let ns_window = msg_send_0(ns_view, sel_registerName(c"window".as_ptr()));
            if !ns_window.is_null() {
                msg_send_0_void(ns_window, sel_registerName(c"unregisterDraggedTypes".as_ptr()));
            }

            // 2. Attach/replace spec-compliant `NSDraggingDestination` methods on `WinitView`.
            let view_cls = object_getClass(ns_view);
            if view_cls.is_null() {
                return;
            }

            let _ = class_replaceMethod(
                view_cls,
                sel_registerName(c"wantsPeriodicDraggingUpdates".as_ptr()),
                wants_periodic_dragging_updates as *const () as *const c_void,
                BOOL_ENC_ARG0,
            );
            let _ = class_replaceMethod(
                view_cls,
                sel_registerName(c"draggingEntered:".as_ptr()),
                dragging_entered as *const () as *const c_void,
                c"Q@:@".as_ptr(),
            );
            let _ = class_replaceMethod(
                view_cls,
                sel_registerName(c"draggingUpdated:".as_ptr()),
                dragging_updated as *const () as *const c_void,
                c"Q@:@".as_ptr(),
            );
            let _ = class_replaceMethod(
                view_cls,
                sel_registerName(c"draggingExited:".as_ptr()),
                dragging_exited as *const () as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_replaceMethod(
                view_cls,
                sel_registerName(c"draggingEnded:".as_ptr()),
                dragging_ended as *const () as *const c_void,
                c"v@:@".as_ptr(),
            );
            let _ = class_replaceMethod(
                view_cls,
                sel_registerName(c"prepareForDragOperation:".as_ptr()),
                prepare_for_drag_operation as *const () as *const c_void,
                BOOL_ENC_ARG1,
            );
            let _ = class_replaceMethod(
                view_cls,
                sel_registerName(c"performDragOperation:".as_ptr()),
                perform_drag_operation as *const () as *const c_void,
                BOOL_ENC_ARG1,
            );

            // 3. Register modern `NSPasteboardTypeFileURL` (`public.file-url`) on `WinitView`.
            let file_url_type = nsstring_from_cstr(c"public.file-url");
            let nsarray_cls = objc_getClass(c"NSArray".as_ptr());
            if !file_url_type.is_null() && !nsarray_cls.is_null() {
                let types = msg_send_1_ptr(
                    nsarray_cls,
                    sel_registerName(c"arrayWithObject:".as_ptr()),
                    file_url_type,
                );
                if !types.is_null() {
                    msg_send_1_void(
                        ns_view,
                        sel_registerName(c"registerForDraggedTypes:".as_ptr()),
                        types,
                    );
                }
            }
        }
    }

    pub fn poll_events() -> MacDropEvents {
        if let Ok(mut st) = shared_state().lock() {
            MacDropEvents {
                hovered_files: st.hovered_files.clone(),
                dropped_files: std::mem::take(&mut st.dropped_files),
            }
        } else {
            MacDropEvents::default()
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    use super::MacDropEvents;

    pub fn install(_cc: &eframe::CreationContext<'_>) {}

    pub fn poll_events() -> MacDropEvents {
        MacDropEvents::default()
    }
}

pub use imp::{install, poll_events};

/// Audio extensions supported by BeatCheck's Symphonia decoder.
pub const SUPPORTED_AUDIO_EXTENSIONS: &[&str] = &["mp3", "wav", "flac", "ogg", "m4a", "aac"];

/// All file extensions BeatCheck can open or accept via drag-and-drop (audio tracks + `.beatcheck` projects).
pub const SUPPORTED_OPEN_EXTENSIONS: &[&str] =
    &["mp3", "wav", "flac", "ogg", "m4a", "aac", "beatcheck"];

/// Returns true if the given path has a supported audio file extension (case-insensitive).
pub fn is_supported_audio_path(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            SUPPORTED_AUDIO_EXTENSIONS
                .iter()
                .any(|s| s.eq_ignore_ascii_case(ext))
        })
}

/// Returns true if the given path can be opened in BeatCheck (either audio track or `.beatcheck` project).
pub fn is_supported_drop_path(path: &std::path::Path) -> bool {
    is_supported_audio_path(path) || crate::project::is_project_path(path)
}

/// Returns the highest-priority supported path (`.beatcheck` first, then supported audio).
pub fn preferred_supported_drop_path(paths: &[PathBuf]) -> Option<&PathBuf> {
    paths
        .iter()
        .find(|p| crate::project::is_project_path(p))
        .or_else(|| paths.iter().find(|p| is_supported_audio_path(p)))
}

/// Picks the best file to load from a list of dropped paths (preferring a `.beatcheck` project or supported audio file).
pub fn pick_dropped_audio_file(paths: &[PathBuf]) -> Option<PathBuf> {
    preferred_supported_drop_path(paths)
        .or_else(|| paths.first())
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognizes_supported_audio_and_project_extensions_case_insensitively() {
        assert!(is_supported_audio_path(std::path::Path::new("track.mp3")));
        assert!(is_supported_audio_path(std::path::Path::new("TRACK.MP3")));
        assert!(is_supported_audio_path(std::path::Path::new("/Users/me/song.wav")));
        assert!(is_supported_audio_path(std::path::Path::new("beat.flac")));
        assert!(is_supported_audio_path(std::path::Path::new("mix.ogg")));
        assert!(is_supported_audio_path(std::path::Path::new("demo.m4a")));
        assert!(is_supported_audio_path(std::path::Path::new("clip.aac")));
        assert!(!is_supported_audio_path(std::path::Path::new("notes.txt")));
        assert!(!is_supported_audio_path(std::path::Path::new("video.mp4")));
        assert!(!is_supported_audio_path(std::path::Path::new("no_extension")));
        assert!(!is_supported_audio_path(std::path::Path::new("edit.beatcheck")));

        assert!(is_supported_drop_path(std::path::Path::new("edit.beatcheck")));
        assert!(is_supported_drop_path(std::path::Path::new("EDIT.BEATCHECK")));
        assert!(is_supported_drop_path(std::path::Path::new("song.mp3")));
        assert!(!is_supported_drop_path(std::path::Path::new("notes.txt")));
    }

    #[test]
    fn picks_project_then_supported_audio_file_first() {
        let paths = vec![
            PathBuf::from("readme.txt"),
            PathBuf::from("song.mp3"),
            PathBuf::from("other.wav"),
        ];
        assert_eq!(pick_dropped_audio_file(&paths), Some(PathBuf::from("song.mp3")));

        let mixed = vec![
            PathBuf::from("song.mp3"),
            PathBuf::from("song.beatcheck"),
        ];
        assert_eq!(
            preferred_supported_drop_path(&mixed),
            Some(&PathBuf::from("song.beatcheck"))
        );
        assert_eq!(
            pick_dropped_audio_file(&mixed),
            Some(PathBuf::from("song.beatcheck"))
        );

        let fallback = vec![PathBuf::from("notes.txt")];
        assert_eq!(preferred_supported_drop_path(&fallback), None);
        assert_eq!(
            pick_dropped_audio_file(&fallback),
            Some(PathBuf::from("notes.txt"))
        );
        assert_eq!(pick_dropped_audio_file(&[]), None);
    }
}
