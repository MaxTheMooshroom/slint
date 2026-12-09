// Copyright © SixtyFPS GmbH <info@slint.dev>
// SPDX-License-Identifier: GPL-3.0-only OR LicenseRef-Slint-Royalty-free-2.0 OR LicenseRef-Slint-Software-3.0

use std::path::PathBuf;
use std::rc::Weak;
use std::time::Duration;

use corelib::DataTransfer;
use corelib::api::LogicalPosition;
use corelib::input::BackendDragEvent;
use corelib::items::{AllowedDragActions, DragAction, DropEvent};
use corelib::lengths::LogicalPoint;
use corelib::platform::WindowAdapter;
use corelib::timers::{Timer, TimerMode};
use corelib::window::WindowInner;
use i_slint_core as corelib;

use crate::winitwindowadapter::WinitWindowAdapter;

const POLL_INTERVAL: Duration = Duration::from_millis(16);

#[derive(Default)]
pub(crate) struct FileDrag {
    paths: Vec<PathBuf>,
    dropped: bool,
    poll_timer: Timer,
}

impl WinitWindowAdapter {
    pub(crate) fn file_hovered(&self, path: &std::path::Path) {
        {
            let mut drag = self.file_drag.borrow_mut();
            let drag = drag.get_or_insert_with(Default::default);
            if drag.dropped {
                *drag = FileDrag::default();
            }
            drag.paths.push(path.to_path_buf());
            if !drag.poll_timer.running() {
                let weak: Weak<Self> = self.self_weak.clone();
                drag.poll_timer.start(TimerMode::Repeated, POLL_INTERVAL, move || {
                    if let Some(adapter) = weak.upgrade() {
                        adapter.dispatch_file_drag(false);
                    }
                });
            }
        }
        self.dispatch_file_drag(false);
    }

    pub(crate) fn file_hover_cancelled(&self) {
        if self.file_drag.borrow_mut().take().is_some() {
            WindowInner::from_pub(self.window()).process_drag_event(BackendDragEvent::Leave);
        }
    }

    pub(crate) fn file_dropped(&self, path: &std::path::Path) {
        {
            let mut drag = self.file_drag.borrow_mut();
            let drag = drag.get_or_insert_with(Default::default);
            if drag.dropped {
                return;
            }
            drag.dropped = true;
            drag.poll_timer.stop();
            if !drag.paths.iter().any(|p| p == path) {
                drag.paths.push(path.to_path_buf());
            }
        }
        self.dispatch_file_drag(true);
    }

    fn dispatch_file_drag(&self, is_drop: bool) {
        let Some(paths) = self.file_drag.borrow().as_ref().map(|drag| drag.paths.clone()) else {
            return;
        };
        let Some(position) = self.drag_cursor_position() else {
            return;
        };
        self.cursor_pos.set(position);

        let mut data = DataTransfer::default();
        data.set_file_paths(paths);
        let mut event = DropEvent::default();
        event.data = data;
        event.position = LogicalPosition::new(position.x, position.y);
        event.proposed_action = DragAction::Copy;
        let allowed = AllowedDragActions { copy: true, move_: false, link: false };

        let event = if is_drop {
            BackendDragEvent::Drop { event, allowed }
        } else {
            BackendDragEvent::Move { event, allowed }
        };
        WindowInner::from_pub(self.window()).process_drag_event(event);
    }

    #[cfg(target_os = "macos")]
    fn drag_cursor_position(&self) -> Option<LogicalPoint> {
        let winit_window = self.winit_window()?;
        let ns_view = crate::macos::ns_view(&winit_window)?;
        let location = ns_view.window()?.mouseLocationOutsideOfEventStream();
        let location = ns_view.convertPoint_fromView(location, None);
        let y =
            if ns_view.isFlipped() { location.y } else { ns_view.frame().size.height - location.y };
        Some(
            self.to_logical(
                winit::dpi::LogicalPosition::new(location.x, y)
                    .to_physical(winit_window.scale_factor()),
            ),
        )
    }

    #[cfg(target_os = "windows")]
    fn drag_cursor_position(&self) -> Option<LogicalPoint> {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows::Win32::Foundation::{HWND, POINT};
        use windows::Win32::Graphics::Gdi::ScreenToClient;
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

        let winit_window = self.winit_window()?;
        let RawWindowHandle::Win32(handle) = winit_window.window_handle().ok()?.as_raw() else {
            return None;
        };
        let hwnd = HWND(handle.hwnd.get() as _);
        let mut point = POINT::default();
        unsafe {
            GetCursorPos(&mut point).ok()?;
            ScreenToClient(hwnd, &mut point).ok().ok()?;
        }
        Some(self.to_logical(winit::dpi::PhysicalPosition::new(point.x as f64, point.y as f64)))
    }

    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    fn drag_cursor_position(&self) -> Option<LogicalPoint> {
        Some(self.cursor_pos.get())
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    fn to_logical(&self, position: winit::dpi::PhysicalPosition<f64>) -> LogicalPoint {
        let position =
            position.to_logical::<f32>(WindowInner::from_pub(self.window()).scale_factor() as f64);
        LogicalPoint::new(position.x, position.y)
    }
}
