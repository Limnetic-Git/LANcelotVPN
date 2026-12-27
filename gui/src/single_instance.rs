use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, SetEvent, WaitForSingleObject, INFINITE,
};

pub struct SingleInstance {
    event: HANDLE,
    show_requested: Arc<AtomicBool>,
}

unsafe impl Send for SingleInstance {}

impl SingleInstance {
    /// If another instance is already running, wakes it up and returns None.
    pub fn acquire() -> Option<Self> {
        let name: Vec<u16> = "Local\\LANcelot_ShowWindow\0".encode_utf16().collect();
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, name.as_ptr()) };
        if event.is_null() {
            return Some(Self {
                event: std::ptr::null_mut(),
                show_requested: Arc::new(AtomicBool::new(false)),
            });
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                SetEvent(event);
                CloseHandle(event);
            }
            return None;
        }
        Some(Self {
            event,
            show_requested: Arc::new(AtomicBool::new(false)),
        })
    }

    pub fn spawn_listener(&self, ctx: egui::Context) {
        if self.event.is_null() {
            return;
        }
        let raw_event = self.event as usize;
        let flag = Arc::clone(&self.show_requested);
        std::thread::spawn(move || {
            let handle = raw_event as HANDLE;
            loop {
                let res = unsafe { WaitForSingleObject(handle, INFINITE) };
                if res != WAIT_OBJECT_0 {
                    break;
                }
                flag.store(true, Ordering::Release);
                ctx.request_repaint();
            }
        });
    }

    pub fn take_show_request(&self) -> bool {
        self.show_requested.swap(false, Ordering::AcqRel)
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if !self.event.is_null() {
            unsafe { CloseHandle(self.event) };
        }
    }
}
