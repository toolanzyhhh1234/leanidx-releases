//! A subtree signal only controls how long the local writer can sleep.
//! The next scan always reads file contents, including after missed events.
use std::{
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    time::Duration,
};
use windows_sys::Win32::{
    Foundation::{HANDLE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0, WAIT_TIMEOUT},
    Storage::FileSystem::{
        FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
        FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME, FILE_NOTIFY_CHANGE_LAST_WRITE,
        FILE_NOTIFY_CHANGE_SIZE,
    },
    System::Threading::WaitForSingleObject,
};

pub(super) struct Monitor {
    root: PathBuf,
    handle: HANDLE,
}

impl Monitor {
    #[allow(unsafe_code)]
    pub fn arm(root: &Path, previous: Option<Self>) -> Option<Self> {
        if let Some(m) = previous.filter(|m| m.root == root) {
            // Re-arm *before* reading. Edits during the scan must wake the next wait.
            // SAFETY: m owns the open notification handle for both operations.
            unsafe {
                match WaitForSingleObject(m.handle, 0) {
                    WAIT_TIMEOUT => return Some(m),
                    WAIT_OBJECT_0 if FindNextChangeNotification(m.handle) != 0 => return Some(m),
                    _ => return None,
                }
            }
        }
        let path: Vec<_> = root.as_os_str().encode_wide().chain([0]).collect();
        let flags = FILE_NOTIFY_CHANGE_FILE_NAME
            | FILE_NOTIFY_CHANGE_DIR_NAME
            | FILE_NOTIFY_CHANGE_LAST_WRITE
            | FILE_NOTIFY_CHANGE_SIZE;
        // SAFETY: the canonical project path is NUL-terminated and live for this call.
        let handle = unsafe { FindFirstChangeNotificationW(path.as_ptr(), 1, flags) };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return None;
        }
        Some(Self {
            root: root.to_owned(),
            handle,
        })
    }

    #[allow(unsafe_code)]
    pub fn quiet(&self, timeout: Duration) -> bool {
        let ms = timeout.as_millis().min((u32::MAX - 1) as u128) as u32;
        // SAFETY: borrowed monitor retains ownership throughout the wait.
        match unsafe { WaitForSingleObject(self.handle, ms) } {
            WAIT_TIMEOUT => true,
            WAIT_OBJECT_0 => false,
            _ => {
                // Avoid a busy loop on a disconnected volume.
                std::thread::sleep(timeout);
                false
            }
        }
    }
}

impl Drop for Monitor {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: only successful registrations construct a Monitor, with a unique handle.
        unsafe {
            FindCloseChangeNotification(self.handle);
        }
    }
}
