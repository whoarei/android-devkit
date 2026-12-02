//! Normal window geometry is independent of maximized/minimized geometry.
use crate::{app::App, domain::*, preferences::WindowPlacement};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc, Mutex,
};
use tauri::{Emitter, Manager};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::*,
    UI::{HiDpi::GetDpiForWindow, WindowsAndMessaging::*},
};

// Leave enough of the workbench on a display to make it usable. Windows can
// report a minimized stub as a normal rectangle during window transitions.
const MIN_VISIBLE_SIZE: f64 = 64.0;

#[derive(Clone, Debug)]
struct DisplayArea {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    scale: f64,
    workspace_offset: (i32, i32),
}

fn fit(saved: &WindowPlacement, areas: &[DisplayArea]) -> Option<WindowPlacement> {
    let area = areas
        .iter()
        .find(|area| area.name == saved.monitor)
        .or_else(|| {
            areas.iter().find(|area| {
                saved.x >= area.x
                    && saved.y >= area.y
                    && i64::from(saved.x) < i64::from(area.x) + i64::from(area.width)
                    && i64::from(saved.y) < i64::from(area.y) + i64::from(area.height)
            })
        })
        .or_else(|| areas.first())?;
    let width = (saved.width * area.scale).round().clamp(
        (480.0 * area.scale).min(area.width as f64),
        area.width as f64,
    ) as i32;
    let height = (saved.height * area.scale).round().clamp(
        (640.0 * area.scale).min(area.height as f64),
        area.height as f64,
    ) as i32;
    let same_monitor = areas
        .iter()
        .any(|candidate| candidate.name == saved.monitor);
    let (x, y) = if same_monitor {
        (
            (saved.x as i64).clamp(
                area.x as i64,
                area.x as i64 + area.width as i64 - width as i64,
            ) as i32,
            (saved.y as i64).clamp(
                area.y as i64,
                area.y as i64 + area.height as i64 - height as i64,
            ) as i32,
        )
    } else {
        (
            area.x + (area.width as i32 - width) / 2,
            area.y + (area.height as i32 - height) / 2,
        )
    };
    Some(WindowPlacement {
        x,
        y,
        width: width as f64 / area.scale,
        height: height as f64 / area.scale,
        scale_factor: area.scale,
        monitor: area.name.clone(),
        maximized: saved.maximized,
    })
}

fn read_placement(hwnd: HWND) -> Result<WINDOWPLACEMENT> {
    let mut placement = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if unsafe { GetWindowPlacement(hwnd, &mut placement) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(placement)
}

fn monitor_info(handle: HMONITOR) -> Result<MONITORINFOEXW> {
    let mut monitor = MONITORINFOEXW::default();
    monitor.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
    if unsafe { GetMonitorInfoW(handle, &mut monitor.monitorInfo) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(monitor)
}

fn usable_bounds(bounds: &RECT, work: &RECT, scale: f64) -> bool {
    let minimum = (MIN_VISIBLE_SIZE * scale).ceil() as i32;
    let width = bounds.right.min(work.right) - bounds.left.max(work.left);
    let height = bounds.bottom.min(work.bottom) - bounds.top.max(work.top);
    width >= minimum.min(work.right - work.left) && height >= minimum.min(work.bottom - work.top)
}

fn on_screen(bounds: &RECT, scale: f64) -> bool {
    let monitor = unsafe { MonitorFromRect(bounds, MONITOR_DEFAULTTONULL) };
    !monitor.is_null()
        && monitor_info(monitor)
            .is_ok_and(|info| usable_bounds(bounds, &info.monitorInfo.rcWork, scale))
}

fn window_scale(hwnd: HWND) -> f64 {
    (unsafe { GetDpiForWindow(hwnd) } as f64 / 96.0).max(0.25)
}

fn capture(hwnd: HWND, placement: &WINDOWPLACEMENT) -> Result<Option<WindowPlacement>> {
    let monitor = monitor_info(unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) })?;
    let scale = window_scale(hwnd);
    let native = placement.rcNormalPosition;
    let work = monitor.monitorInfo.rcWork;
    let screen = monitor.monitorInfo.rcMonitor;
    // Ordinary windows use workspace coordinates for WINDOWPLACEMENT.
    let tool_window =
        unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW != 0;
    let (dx, dy) = if tool_window {
        (0, 0)
    } else {
        (work.left - screen.left, work.top - screen.top)
    };
    let normal = RECT {
        left: native.left + dx,
        top: native.top + dy,
        right: native.right + dx,
        bottom: native.bottom + dy,
    };
    if !usable_bounds(&normal, &work, scale) && !on_screen(&normal, scale) {
        return Ok(None);
    }
    Ok(Some(WindowPlacement {
        x: normal.left,
        y: normal.top,
        width: (normal.right - normal.left) as f64 / scale,
        height: (normal.bottom - normal.top) as f64 / scale,
        scale_factor: scale,
        monitor: String::from_utf16_lossy(
            &monitor.szDevice[..monitor
                .szDevice
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(monitor.szDevice.len())],
        ),
        maximized: placement.showCmd == SW_SHOWMAXIMIZED as u32
            || (unsafe { IsIconic(hwnd) } != 0 && placement.flags & WPF_RESTORETOMAXIMIZED != 0),
    }))
}

fn display_areas(window: &tauri::Window) -> Result<Vec<DisplayArea>> {
    let mut monitors = window.available_monitors().map_err(window_error)?;
    let primary = window.primary_monitor().ok().flatten();
    monitors.sort_by_key(|monitor| {
        primary
            .as_ref()
            .is_none_or(|primary| primary.name() != monitor.name())
    });
    Ok(monitors
        .iter()
        .map(|monitor| {
            let work = monitor.work_area();
            let screen = monitor.position();
            DisplayArea {
                name: monitor.name().cloned().unwrap_or_default(),
                x: work.position.x,
                y: work.position.y,
                width: work.size.width,
                height: work.size.height,
                scale: monitor.scale_factor(),
                workspace_offset: (work.position.x - screen.x, work.position.y - screen.y),
            }
        })
        .collect())
}

fn window_error(error: tauri::Error) -> AppError {
    AppError::new("WINDOW", error.to_string())
}

fn usable_saved_size(placement: &WindowPlacement) -> bool {
    placement.width.is_finite()
        && placement.height.is_finite()
        && placement.width >= MIN_VISIBLE_SIZE
        && placement.height >= MIN_VISIBLE_SIZE
}

#[derive(Default)]
struct Pending {
    latest: Option<WindowPlacement>,
    saved: Option<WindowPlacement>,
}
impl Pending {
    fn last_usable(&self) -> Option<WindowPlacement> {
        self.latest
            .as_ref()
            .filter(|placement| usable_saved_size(placement))
            .or_else(|| {
                self.saved
                    .as_ref()
                    .filter(|placement| usable_saved_size(placement))
            })
            .cloned()
    }
}
struct WindowPersistence {
    ready: AtomicBool,
    pending: Mutex<Pending>,
    signal: mpsc::Sender<()>,
}
impl WindowPersistence {
    fn flush(&self, app: &App) {
        let mut pending = self.pending.lock().unwrap();
        if pending.latest == pending.saved {
            return;
        }
        if let Some(placement) = pending.latest.as_ref() {
            match app.store.save_window_placement(placement) {
                Ok(()) => pending.saved = pending.latest.clone(),
                Err(error) => {
                    eprintln!("Window preferences: {error}");
                    if let Some(handle) = app.handle.lock().unwrap().as_ref() {
                        let _ = handle.emit_to(
                            "main",
                            "task-error",
                            AppError::new("UI_PREFERENCE", "窗口位置和大小保存失败，请重试。"),
                        );
                    }
                }
            }
        }
    }
}

fn repair_bounds(window: &tauri::Window) -> Result<()> {
    let hwnd = window.hwnd().map_err(window_error)?.0;
    if unsafe { IsIconic(hwnd) != 0 || IsWindowVisible(hwnd) == 0 } {
        return Ok(());
    }
    let mut native = read_placement(hwnd)?;
    let normal = capture(hwnd, &native)?;
    let mut current = RECT::default();
    if unsafe { GetWindowRect(hwnd, &mut current) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    if normal.is_some() && on_screen(&current, window_scale(hwnd)) {
        return Ok(());
    }

    let areas = display_areas(window)?;
    let Some(primary) = areas.first() else {
        return Ok(());
    };
    let preferred = normal
        .or_else(|| {
            let persistence = window.try_state::<Arc<WindowPersistence>>()?;
            persistence.inner().pending.lock().unwrap().last_usable()
        })
        .unwrap_or_else(|| {
            let (width, height) = window
                .app_handle()
                .config()
                .app
                .windows
                .iter()
                .find(|config| config.label == window.label())
                .map_or((1280.0, 800.0), |config| (config.width, config.height));
            WindowPlacement {
                x: primary.x + (primary.width as i32 - (width * primary.scale).round() as i32) / 2,
                y: primary.y
                    + (primary.height as i32 - (height * primary.scale).round() as i32) / 2,
                width,
                height,
                scale_factor: primary.scale,
                monitor: primary.name.clone(),
                maximized: false,
            }
        });
    let Some(fitted) = fit(&preferred, &areas) else {
        return Ok(());
    };
    let area = areas
        .iter()
        .find(|area| area.name == fitted.monitor)
        .unwrap();
    let (dx, dy) = if unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW != 0
    {
        (0, 0)
    } else {
        area.workspace_offset
    };
    let left = fitted.x - dx;
    let top = fitted.y - dy;
    // Preserve showCmd so a maximized window stays maximized. Correct its
    // normal rectangle as well so Windows can restore it later.
    native.rcNormalPosition = RECT {
        left,
        top,
        right: left + (fitted.width * fitted.scale_factor).round() as i32,
        bottom: top + (fitted.height * fitted.scale_factor).round() as i32,
    };
    if unsafe { SetWindowPlacement(hwnd, &native) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn show(window: tauri::Window) {
    let target = window.clone();
    if let Err(error) = window.run_on_main_thread(move || {
        if target.is_minimized().unwrap_or(false) {
            let _ = target.unminimize();
        }
        let _ = target.show();
        if let Err(error) = repair_bounds(&target) {
            eprintln!("Window recovery: {error}");
        }
        let _ = target.set_focus();
    }) {
        eprintln!("Show window: {error}");
    }
}

pub fn install(window: &tauri::WebviewWindow, app: &Arc<App>) -> Result<()> {
    let preferences = app.store.preferences()?;
    let (sender, receiver) = mpsc::channel();
    let persistence = Arc::new(WindowPersistence {
        ready: AtomicBool::new(false),
        pending: Mutex::new(Pending {
            latest: None,
            saved: preferences.window.clone(),
        }),
        signal: sender,
    });
    window.manage(persistence.clone());
    let weak_state = Arc::downgrade(app);
    let weak_persistence = Arc::downgrade(&persistence);
    std::thread::spawn(move || {
        while receiver.recv().is_ok() {
            while receiver
                .recv_timeout(std::time::Duration::from_millis(250))
                .is_ok()
            {}
            let (Some(app), Some(persistence)) = (weak_state.upgrade(), weak_persistence.upgrade())
            else {
                break;
            };
            persistence.flush(&app);
        }
    });
    if let Some(saved) = preferences.window.filter(usable_saved_size) {
        let areas = display_areas(&window.as_ref().window())?;
        if let Some(placement) = fit(&saved, &areas) {
            let area = areas
                .iter()
                .find(|area| area.name == placement.monitor)
                .unwrap();
            window
                .set_min_size(Some(tauri::LogicalSize::new(
                    480.0_f64.min(area.width as f64 / area.scale),
                    640.0_f64.min(area.height as f64 / area.scale),
                )))
                .map_err(|error| AppError::new("WINDOW", error.to_string()))?;
            let hwnd = window
                .hwnd()
                .map_err(|error| AppError::new("WINDOW", error.to_string()))?
                .0;
            unsafe {
                if SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    placement.x,
                    placement.y,
                    (placement.width * placement.scale_factor).round() as i32,
                    (placement.height * placement.scale_factor).round() as i32,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                ) == 0
                {
                    return Err(std::io::Error::last_os_error().into());
                }
            }
            if placement.maximized {
                window
                    .maximize()
                    .map_err(|error| AppError::new("WINDOW", error.to_string()))?;
            }
        }
    }
    persistence.ready.store(true, Ordering::SeqCst);
    Ok(())
}

pub fn on_event(window: &tauri::Window, event: &tauri::WindowEvent) {
    if window.label() != "main" {
        return;
    }
    let Some(persistence) = window.try_state::<Arc<WindowPersistence>>() else {
        return;
    };
    if !persistence.ready.load(Ordering::SeqCst) {
        return;
    }
    if matches!(event, tauri::WindowEvent::Focused(true)) {
        // A taskbar button can activate the existing HWND directly, without
        // going through the tray or the single-instance launch handler. Let
        // Windows finish activation before inspecting the restored bounds.
        let window = window.clone();
        tauri::async_runtime::spawn(async move {
            let target = window.clone();
            let _ = window.run_on_main_thread(move || {
                if target.is_focused().unwrap_or(false) {
                    if let Err(error) = repair_bounds(&target) {
                        eprintln!("Window recovery: {error}");
                    }
                }
            });
        });
    }
    if matches!(
        event,
        tauri::WindowEvent::Moved(_)
            | tauri::WindowEvent::Resized(_)
            | tauri::WindowEvent::ScaleFactorChanged { .. }
            | tauri::WindowEvent::CloseRequested { .. }
            | tauri::WindowEvent::Focused(false)
    ) {
        let placement = window
            .hwnd()
            .map_err(window_error)
            .and_then(|hwnd| read_placement(hwnd.0).and_then(|native| capture(hwnd.0, &native)));
        if let Ok(Some(placement)) = placement {
            persistence.pending.lock().unwrap().latest = Some(placement);
            let _ = persistence.signal.send(());
        }
    }
    if matches!(
        event,
        tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Destroyed
    ) {
        if let Some(app) = window.try_state::<Arc<App>>() {
            persistence.flush(app.inner());
        }
    }
}

pub fn flush(handle: &tauri::AppHandle) {
    if let (Some(persistence), Some(app)) = (
        handle.try_state::<Arc<WindowPersistence>>(),
        handle.try_state::<Arc<App>>(),
    ) {
        persistence.flush(app.inner());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn saved() -> WindowPlacement {
        WindowPlacement {
            x: -1800,
            y: 100,
            width: 1000.0,
            height: 700.0,
            scale_factor: 1.0,
            monitor: "secondary".into(),
            maximized: true,
        }
    }
    #[test]
    fn disconnected_display_is_centered_and_large_windows_fit_work_area() {
        let area = DisplayArea {
            name: "primary".into(),
            x: 0,
            y: 40,
            width: 1920,
            height: 1040,
            scale: 1.5,
            workspace_offset: (0, 40),
        };
        let placement = fit(&saved(), &[area]).unwrap();
        assert_eq!((placement.x, placement.y), (210, 40));
        assert_eq!(placement.width, 1000.0);
        assert_eq!(placement.height * placement.scale_factor, 1040.0);
        assert!(placement.maximized);
    }
    #[test]
    fn negative_coordinates_and_changed_dpi_preserve_reachable_normal_bounds() {
        let area = DisplayArea {
            name: "secondary".into(),
            x: -2560,
            y: -200,
            width: 2560,
            height: 1400,
            scale: 2.0,
            workspace_offset: (0, 0),
        };
        let placement = fit(&saved(), &[area]).unwrap();
        assert_eq!((placement.x, placement.y), (-2000, -200));
        assert_eq!((placement.width, placement.height), (1000.0, 700.0));
        assert_eq!(placement.scale_factor, 2.0);
        assert!(fit(&saved(), &[]).is_none());
    }

    #[test]
    fn minimized_stub_is_unusable_even_when_reported_at_a_visible_position() {
        let work = RECT {
            left: -2560,
            top: 40,
            right: 0,
            bottom: 1440,
        };
        let parked = RECT {
            left: -32000,
            top: -32000,
            right: -31763,
            bottom: -31961,
        };
        let stub = RECT {
            left: -2400,
            top: 80,
            right: -2163,
            bottom: 119,
        };
        let normal = RECT {
            left: -2400,
            top: 80,
            right: -900,
            bottom: 1130,
        };
        assert!(!usable_bounds(&parked, &work, 1.5));
        assert!(!usable_bounds(&stub, &work, 1.5));
        assert!(usable_bounds(&normal, &work, 1.5));

        let persisted = saved();
        let pending = Pending {
            latest: Some(WindowPlacement {
                width: 158.0,
                height: 26.0,
                ..persisted.clone()
            }),
            saved: Some(persisted.clone()),
        };
        assert_eq!(pending.last_usable(), Some(persisted));
    }
}
