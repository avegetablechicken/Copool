//! The status bar panel, as in Coport and the SwiftUI menu bar extra: shown
//! under the tray icon, sized to its content and hidden when it loses focus.

use crate::placement::{self, Rect};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Mutex,
    },
    time::Duration,
};
use tauri::{tray::TrayIcon, AppHandle, Emitter, Manager, Monitor, WebviewWindow, WindowEvent};

pub const LABEL: &str = "main";
/// macOS places windows in points, shared by screens of different scales;
/// elsewhere layout uses physical pixels.
const IN_POINTS: bool = cfg!(target_os = "macos");
/// Panel width in logical points; the height follows the content.
const WIDTH: f64 = 360.0;
const MIN_HEIGHT: f64 = 240.0;
const DEFAULT_HEIGHT: f64 = 560.0;
/// Focus loss hides the panel after this delay unless a tray click intervenes:
/// clicking the icon of an open panel must close it, not close and reopen it.
const DISMISS_DELAY: Duration = Duration::from_millis(100);

#[derive(Default)]
pub struct PanelState {
    /// Bumped by every show and tray click; stale dismissals compare unequal.
    generation: AtomicU64,
    /// Set while a system dialog opened from the panel holds focus.
    modal: AtomicBool,
    anchor: Mutex<Option<Rect>>,
    content_height: Mutex<Option<f64>>,
    tray: Mutex<Option<TrayIcon>>,
}

fn window(app: &AppHandle) -> Option<WebviewWindow> {
    app.get_webview_window(LABEL)
}

fn state(app: &AppHandle) -> tauri::State<'_, PanelState> {
    app.state::<PanelState>()
}

/// Keeps the tray icon so that menu items and relaunches can anchor the panel.
pub fn set_tray(app: &AppHandle, tray: TrayIcon) {
    *state(app).tray.lock().unwrap() = Some(tray);
}

/// A tray rectangle in tao's physical desktop coordinates; some
/// StatusNotifierItem hosts report only the click point.
pub fn anchor(rect: tauri::Rect, position: tauri::PhysicalPosition<f64>) -> Rect {
    let p = rect.position.to_physical::<f64>(1.0);
    let s = rect.size.to_physical::<f64>(1.0);
    if s.width > 0.0 {
        Rect {
            x: p.x,
            y: p.y,
            w: s.width,
            h: s.height,
        }
    } else {
        Rect {
            x: position.x,
            y: position.y,
            w: 0.0,
            h: 0.0,
        }
    }
}

/// The tray icon's current rectangle, when the platform reports one.
pub fn tray_anchor(app: &AppHandle) -> Option<Rect> {
    let tray = state(app).tray.lock().unwrap().clone()?;
    let rect = tray.rect().ok().flatten()?;
    Some(anchor(rect, tauri::PhysicalPosition::new(0.0, 0.0))).filter(|r| r.w > 0.0)
}

/// Shows the panel under `anchor`; without one, where it was last shown, or
/// under the tray icon the first time.
pub fn show(app: &AppHandle, anchor: Option<Rect>) {
    present(app, anchor, false);
}

/// The frontend's notice that the panel appeared.
#[derive(Clone, serde::Serialize)]
struct Shown {
    /// Keyboard navigation of the menu bar (macOS 27) opened it, so ←/→ the
    /// panel does not use move along the menu bar.
    keyboard: bool,
}

/// Shows and focuses the panel as `show`; `keyboard` when menu bar keyboard
/// navigation opened it. Focus activates the app, so its shortcuts arrive as
/// they do after a click.
pub fn present(app: &AppHandle, anchor: Option<Rect>, keyboard: bool) {
    let panel = state(app);
    panel.generation.fetch_add(1, Ordering::SeqCst);
    let known = panel.anchor.lock().unwrap().is_some();
    if let Some(anchor) = anchor.or_else(|| (!known).then(|| tray_anchor(app)).flatten()) {
        *panel.anchor.lock().unwrap() = Some(layout_anchor(app, anchor));
    }
    let Some(w) = window(app) else {
        return;
    };
    let hidden = !w.is_visible().unwrap_or(false);
    join_active_space(&w);
    layout(&w, &panel, hidden);
    let _ = w.show();
    let _ = w.set_focus();
    let _ = w.emit("panel-shown", Shown { keyboard });
}

/// Shows the panel in whichever space is active, including a full-screen
/// app's, as the menu bar it hangs from; a plain window stays in the desktop
/// space it was first shown in, and showing it switches back there.
fn join_active_space(w: &WebviewWindow) {
    #[cfg(target_os = "macos")]
    if let Ok(ns_window) = w.ns_window() {
        use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};
        // AppKit's windows are used on the main thread only.
        if ns_window.is_null() || objc2::MainThreadMarker::new().is_none() {
            eprintln!("The panel joins the active space only on the main thread");
            return;
        }
        // SAFETY: Tauri returns the panel's NSWindow, non-null, used here on
        // the main thread, as just checked.
        let ns_window = unsafe { &*ns_window.cast::<NSWindow>() };
        ns_window.setCollectionBehavior(
            ns_window.collectionBehavior()
                | NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
    }
    #[cfg(not(target_os = "macos"))]
    let _ = w;
}

pub fn hide(app: &AppHandle) {
    if let Some(w) = window(app) {
        let _ = w.hide();
        let _ = w.emit("panel-hidden", ());
    }
    #[cfg(target_os = "macos")]
    crate::status_item::end_session(app);
}

pub fn toggle(app: &AppHandle, anchor: Option<Rect>) {
    state(app).generation.fetch_add(1, Ordering::SeqCst);
    let visible = window(app).is_some_and(|w| w.is_visible().unwrap_or(false));
    if visible {
        hide(app);
    } else {
        show(app, anchor);
    }
}

/// Keeps the panel open while a system dialog has focus; ending the modal
/// returns focus to the panel.
pub fn set_modal(app: &AppHandle, modal: bool) {
    state(app).modal.store(modal, Ordering::SeqCst);
    if !modal {
        let handle = app.clone();
        let _ = app.run_on_main_thread(move || show(&handle, None));
    }
}

/// Whether a system dialog opened from the panel is open.
#[cfg(target_os = "macos")]
pub fn is_modal(app: &AppHandle) -> bool {
    state(app).modal.load(Ordering::SeqCst)
}

/// Resizes the panel to the frontend's content height and re-anchors it.
pub fn fit(app: &AppHandle, height: f64) {
    if !height.is_finite() {
        return;
    }
    let panel = state(app);
    *panel.content_height.lock().unwrap() = Some(height);
    if let Some(w) = window(app) {
        if w.is_visible().unwrap_or(false) {
            layout(&w, &panel, false);
        }
    }
}

/// The tray's rectangle in layout units, taken while the pointer is still on
/// the clicked menu bar.
#[cfg(target_os = "macos")]
fn layout_anchor(app: &AppHandle, anchor: Rect) -> Rect {
    let primary = app.primary_monitor().ok().flatten();
    let mut monitors = app.available_monitors().unwrap_or_default();
    if let Some(primary) = &primary {
        monitors.sort_by_key(|m| m.position() != primary.position());
    }
    let screens: Vec<_> = monitors
        .iter()
        .map(|m| (bounds(m), m.scale_factor()))
        .collect();
    // tao reports the pointer in physical pixels of the primary screen.
    let scale = primary.map_or(1.0, |m| m.scale_factor());
    let pointer = app
        .cursor_position()
        .ok()
        .map(|p| (p.x / scale, p.y / scale));
    placement::status_item_points(anchor, &screens, pointer)
}

#[cfg(not(target_os = "macos"))]
fn layout_anchor(_: &AppHandle, anchor: Rect) -> Rect {
    anchor
}

/// Where the tray icon probably is, from the pointer on its menu; Linux trays
/// report no icon geometry.
#[cfg(target_os = "linux")]
pub fn menu_anchor(app: &AppHandle) -> Option<Rect> {
    let p = app.cursor_position().ok()?;
    let m = app
        .available_monitors()
        .ok()?
        .into_iter()
        .find(|m| bounds(m).contains(p.x, p.y))?;
    placement::menu_anchor((p.x, p.y), bounds(&m), m.scale_factor())
}

/// A monitor's rectangle in layout units.
fn bounds(m: &Monitor) -> Rect {
    let unit = if IN_POINTS { m.scale_factor() } else { 1.0 };
    let (p, s) = (m.position(), m.size());
    Rect {
        x: p.x as f64 / unit,
        y: p.y as f64 / unit,
        w: s.width as f64 / unit,
        h: s.height as f64 / unit,
    }
}

/// Sizes and positions the window on the monitor holding the anchor; with
/// `appearing`, before the hidden panel is shown.
fn layout(w: &WebviewWindow, panel: &PanelState, appearing: bool) {
    let anchor = *panel.anchor.lock().unwrap();
    let monitor = anchor
        .and_then(|a| {
            let (x, y) = a.center();
            w.available_monitors()
                .ok()?
                .into_iter()
                .find(|m| bounds(m).contains(x, y))
        })
        .or_else(|| w.primary_monitor().ok().flatten())
        .or_else(|| w.current_monitor().ok().flatten());
    let Some(m) = monitor else {
        return;
    };
    let screen = bounds(&m);
    // Layout units per logical point.
    let unit = if IN_POINTS { 1.0 } else { m.scale_factor() };
    let max_height = (screen.h / unit * 0.85).max(MIN_HEIGHT);
    let height = panel
        .content_height
        .lock()
        .unwrap()
        .unwrap_or(DEFAULT_HEIGHT)
        .clamp(MIN_HEIGHT, max_height);
    // X11 compositors show a resized window before WebKitGTK has repainted
    // it, which flashes the panel blank, so on Linux the window keeps its
    // largest height and the panel takes the part of it that it fits.
    let window_height = if cfg!(target_os = "linux") {
        max_height
    } else {
        height
    };
    let _ = w.set_size(tauri::LogicalSize::new(WIDTH, window_height));
    let (x, y) = placement::place(anchor, (WIDTH * unit, height * unit), screen, unit);
    // The window holds the panel and stays on the screen.
    let top = y
        .min(screen.y + screen.h - window_height * unit)
        .max(screen.y);
    let _ = if IN_POINTS {
        w.set_position(tauri::LogicalPosition::new(x, top))
    } else {
        w.set_position(tauri::PhysicalPosition::new(x, top))
    };
    #[cfg(target_os = "linux")]
    {
        if appearing {
            crate::backdrop::capture(w, &m, x, top, WIDTH * unit);
        } else {
            crate::backdrop::follow(w, x, top);
        }
        frame(w, (y - top) / unit, height);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = appearing;
}

/// Where the panel lies in its window, in logical points.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, serde::Serialize)]
struct Frame {
    top: f64,
    height: f64,
}

/// Draws the panel `height` tall at `top` within its window; clicks on the
/// rest of the window reach what lies under it.
#[cfg(target_os = "linux")]
fn frame(w: &WebviewWindow, top: f64, height: f64) {
    use gdk::cairo::{RectangleInt, Region};
    use gtk::prelude::WidgetExt;
    if let Some(window) = w.gtk_window().ok().and_then(|gtk| gtk.window()) {
        let rect = RectangleInt::new(0, top.round() as i32, WIDTH as i32, height.ceil() as i32);
        window.input_shape_combine_region(&Region::create_rectangle(&rect), 0, 0);
    }
    let _ = w.emit("panel-frame", Frame { top, height });
}

pub fn on_window_event(w: &tauri::Window, event: &WindowEvent) {
    if w.label() != LABEL {
        return;
    }
    let app = w.app_handle().clone();
    match event {
        WindowEvent::Focused(false) => {
            let token = state(&app).generation.load(Ordering::SeqCst);
            std::thread::spawn(move || {
                std::thread::sleep(DISMISS_DELAY);
                let handle = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let panel = state(&handle);
                    let current = panel.generation.load(Ordering::SeqCst) == token;
                    let modal = panel.modal.load(Ordering::SeqCst);
                    let focused = window(&handle).is_some_and(|w| w.is_focused().unwrap_or(false));
                    if current && !modal && !focused {
                        hide(&handle);
                    }
                });
            });
        }
        WindowEvent::CloseRequested { api, .. } => {
            api.prevent_close();
            hide(&app);
        }
        _ => {}
    }
}
