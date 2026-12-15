use std::ffi::OsStr;

use bevy::app::{Main, MainScheduleOrder};
use bevy::ecs::{schedule::ScheduleLabel, system::NonSendMarker};
use bevy::prelude::*;
use bevy::window::{RawHandleWrapper, WindowLevel, WindowMode};
use bevy::winit::WINIT_WINDOWS;
use raw_window_handle::RawWindowHandle;
use winsafe::{DwmAttr, HWND, HwndPlace, POINT, SIZE, co};

#[derive(Component)]
struct DeferredShow;

#[derive(ScheduleLabel, Clone, Debug, PartialEq, Eq, Hash)]
struct BackgroundWindows;

#[derive(ScheduleLabel, Clone, Debug, PartialEq, Eq, Hash)]
struct AfterWindowSync;

#[derive(Component)]
struct PendingSize {
    maximize: bool,
    minimize: Option<bool>,
}

pub(super) fn install(app: &mut App, activation: Option<&OsStr>) {
    if activation == Some(OsStr::new("true")) {
        return;
    }

    // WindowPlugin has already spawned the primary. Winit creates native windows later.
    let world = app.world_mut();
    let mut pending = Vec::new();
    for (entity, mut window) in world
        .query_filtered::<(Entity, &mut Window), Without<RawHandleWrapper>>()
        .iter_mut(world)
    {
        if prepare(&mut window) {
            pending.push(entity);
        }
    }
    for entity in pending {
        world.entity_mut(entity).insert(DeferredShow);
    }
    // Winit propagates Window changes in Last. Include requests from PostUpdate.
    let mut order = world.resource_mut::<MainScheduleOrder>();
    order.insert_before(Last, BackgroundWindows);
    order.insert_after(Last, AfterWindowSync);
    // Before the runner starts there is no schedule between adding a window and
    // native creation. Once running, defer only after the host's final frame edits.
    let observer = world.add_observer(prepare_added).id();
    app.add_systems(
        Main,
        (move |mut commands: Commands| {
            commands.entity(observer).despawn();
        })
        .before(Main::run_main)
        .run_if(run_once),
    )
    .add_observer(restore_visibility)
    .add_systems(Main, prepare_new.after(Main::run_main))
    .add_systems(BackgroundWindows, apply_requests)
    .add_systems(AfterWindowSync, finish_sizes);
}

fn prepare(window: &mut Window) -> bool {
    if window.mode != WindowMode::Windowed {
        return false;
    }
    window.focused = false;
    if window.window_level == WindowLevel::AlwaysOnTop {
        window.window_level = WindowLevel::Normal;
    }
    std::mem::take(&mut window.visible)
}

fn prepare_added(
    event: On<Add<Window>>,
    mut windows: Query<&mut Window, Without<RawHandleWrapper>>,
    mut commands: Commands,
) {
    if let Ok(mut window) = windows.get_mut(event.entity)
        && prepare(&mut window)
    {
        commands.entity(event.entity).insert(DeferredShow);
    }
}

fn prepare_new(
    mut windows: Query<(Entity, &mut Window), (Without<RawHandleWrapper>, Changed<Window>)>,
    mut commands: Commands,
) {
    for (entity, mut window) in &mut windows {
        if prepare(&mut window) {
            commands.entity(entity).insert(DeferredShow);
        }
    }
}

fn restore_visibility(
    event: On<Add<RawHandleWrapper>>,
    mut windows: Query<&mut Window, With<DeferredShow>>,
    mut commands: Commands,
) {
    if let Ok(mut window) = windows.get_mut(event.entity) {
        window.visible = true;
        commands.entity(event.entity).remove::<DeferredShow>();
    }
}

fn apply_requests(
    mut commands: Commands,
    mut windows: Query<(Entity, &mut Window, &RawHandleWrapper), Changed<Window>>,
    _main_thread: NonSendMarker,
) {
    WINIT_WINDOWS.with_borrow(|native| {
        for (entity, mut window, raw) in &mut windows {
            if window.mode != WindowMode::Windowed {
                continue;
            }
            let Some(winit) = native.get_window(entity) else {
                continue;
            };
            // Leave genuine focus events (including clicks) alone.
            if window.focused && !winit.has_focus() {
                window.focused = false;
            }
            if window.window_level == WindowLevel::AlwaysOnTop {
                window.window_level = WindowLevel::Normal;
            }
            let show = window.visible && winit.is_visible() == Some(false);
            if !show && winit.has_focus() {
                continue;
            }

            // Read a copy first so Winit still handles requests if lookup fails.
            let mut requests = window.internal;
            let maximize = requests.take_maximize_request();
            let minimize = requests.take_minimize_request();
            if !show && maximize.is_none() && minimize.is_none() {
                continue;
            }
            let hwnd = match native_handle(raw) {
                Ok(hwnd) => hwnd,
                Err(error) => {
                    warn!(%entity, %error, "Could not resolve BRP window, using Winit placement");
                    continue;
                }
            };
            window.internal = requests;
            // Winit restores maximized windows with an activating SW_RESTORE
            // before moving them. Restore in the background before that move.
            if maximize == Some(false) && hwnd.IsZoomed() {
                resize_behind(entity, &hwnd, window.visible && !show, Some(false), None);
                winit.request_redraw();
            }
            if show {
                let enabled = hwnd.IsWindowEnabled();
                hwnd.EnableWindow(false);
                place(entity, &hwnd, true);
                winit.set_visible(true);
                // Winit rewrites native styles when it updates visibility.
                place(entity, &hwnd, true);
                hwnd.EnableWindow(enabled);
                winit.request_redraw();
            }
            // A new maximization must follow the move or Winit would undo it.
            let maximize = maximize == Some(true);
            if maximize || minimize.is_some() {
                commands
                    .entity(entity)
                    .insert(PendingSize { maximize, minimize });
            }
        }
    });
}

fn finish_sizes(
    mut commands: Commands,
    windows: Query<(Entity, &Window, &RawHandleWrapper, &PendingSize)>,
    _main_thread: NonSendMarker,
) {
    for (entity, window, raw, request) in &windows {
        commands.entity(entity).remove::<PendingSize>();
        match native_handle(raw) {
            Ok(hwnd) => {
                resize_behind(
                    entity,
                    &hwnd,
                    window.visible,
                    request.maximize.then_some(true),
                    request.minimize,
                );
                WINIT_WINDOWS.with_borrow(|native| {
                    if let Some(winit) = native.get_window(entity) {
                        winit.request_redraw();
                    }
                });
            }
            Err(error) => warn!(%entity, %error, "BRP window unavailable after Winit sync"),
        }
    }
}

// Winit uses activating SW_MAXIMIZE and SW_RESTORE. Keep the native window
// out of the compositor while Windows temporarily raises it during resizing.
fn resize_behind(
    entity: Entity,
    hwnd: &HWND,
    visible: bool,
    maximize: Option<bool>,
    minimize: Option<bool>,
) {
    let cloaked = match cloak_for_resize(hwnd) {
        Ok(changed) => changed,
        Err(error) => {
            warn!(%entity, %error, "Could not hide the BRP window transition");
            false
        }
    };
    let enabled = hwnd.IsWindowEnabled();
    let style = hwnd.style_ex();
    hwnd.set_style_ex(style | co::WS_EX::NOACTIVATE);
    hwnd.EnableWindow(false);
    if let Some(value) = maximize
        && value != hwnd.IsZoomed()
    {
        hwnd.ShowWindow(if value {
            co::SW::SHOWMAXIMIZED
        } else {
            co::SW::SHOWNOACTIVATE
        });
    }
    if let Some(value) = minimize
        && value != hwnd.IsIconic()
    {
        hwnd.ShowWindow(if value {
            co::SW::SHOWMINNOACTIVE
        } else {
            co::SW::SHOWNOACTIVATE
        });
    }
    place(entity, hwnd, visible);
    hwnd.set_style_ex(style);
    hwnd.EnableWindow(enabled);
    if cloaked && let Err(error) = hwnd.DwmSetWindowAttribute(DwmAttr::Cloak(false)) {
        error!(%entity, %error, "Could not restore BRP window after resizing");
    }
}

fn cloak_for_resize(hwnd: &HWND) -> winsafe::HrResult<bool> {
    let state = hwnd.DwmGetWindowAttribute(co::DWMWA::CLOAKED)?;
    if matches!(state, DwmAttr::Cloaked(flags) if flags.has(co::DWM_CLOAKED::APP)) {
        return Ok(false);
    }
    hwnd.DwmSetWindowAttribute(DwmAttr::Cloak(true))?;
    Ok(true)
}

fn native_handle(raw: &RawHandleWrapper) -> Result<HWND> {
    let RawWindowHandle::Win32(raw) = raw.get_window_handle() else {
        return Err("expected a Win32 window".into());
    };
    // Resolve a safe HWND only among windows owned by the Winit thread.
    let mut found = None;
    winsafe::EnumThreadWindows(winsafe::GetCurrentThreadId(), |hwnd| {
        if hwnd.ptr() as isize == raw.hwnd.get() {
            found = Some(hwnd);
        }
        true
    })?;
    found.ok_or_else(|| "window missing from Winit thread".into())
}

fn place(entity: Entity, hwnd: &HWND, visible: bool) {
    let visibility = if visible {
        co::SWP::SHOWWINDOW
    } else {
        co::SWP::HIDEWINDOW
    };
    if let Err(error) = hwnd.SetWindowPos(
        HwndPlace::Place(co::HWND_PLACE::BOTTOM),
        POINT::default(),
        SIZE::default(),
        co::SWP::NOMOVE | co::SWP::NOSIZE | co::SWP::NOACTIVATE | visibility,
    ) {
        warn!(%entity, %error, "Could not restore BRP window placement");
    }
}

#[cfg(test)]
mod tests {
    use bevy::window::{MonitorSelection, PrimaryWindow, WindowLevel, WindowMode};

    use super::*;

    #[test]
    fn defers_visible_windows_before_native_creation_without_forcing_hidden_windows_open() {
        for activation in [None, Some("false"), Some("invalid")] {
            let mut app = App::new();
            let primary = app
                .world_mut()
                .spawn((Window::default(), PrimaryWindow))
                .id();
            let hidden = app
                .world_mut()
                .spawn(Window {
                    visible: false,
                    ..default()
                })
                .id();
            install(&mut app, activation.map(OsStr::new));
            let secondary = app
                .world_mut()
                .spawn(Window {
                    window_level: WindowLevel::AlwaysOnTop,
                    ..default()
                })
                .id();
            for entity in [primary, secondary] {
                let window = app.world().get::<Window>(entity).unwrap();
                assert!(!window.focused);
                assert!(!window.visible);
                assert_eq!(window.window_level, WindowLevel::Normal);
                assert!(app.world().get::<DeferredShow>(entity).is_some());
            }
            assert!(!app.world().get::<Window>(hidden).unwrap().visible);
            assert!(app.world().get::<DeferredShow>(hidden).is_none());
        }
    }

    #[test]
    fn handles_the_last_request_before_winit_creates_a_secondary_window() {
        let mut app = App::new();
        install(&mut app, None);
        app.add_systems(Startup, |mut commands: Commands| {
            commands.spawn(Window::default());
            commands.spawn(Window {
                visible: false,
                ..default()
            });
        });
        app.add_systems(PostUpdate, |mut windows: Query<&mut Window>| {
            for mut window in &mut windows {
                window.title = if window.visible { "hide" } else { "show" }.into();
                window.visible = !window.visible;
                window.focused = true;
                window.window_level = WindowLevel::AlwaysOnTop;
            }
        });
        app.update();
        let world = app.world_mut();
        let mut titles = Vec::new();
        for (window, pending) in world.query::<(&Window, Has<DeferredShow>)>().iter(world) {
            titles.push(window.title.as_str());
            assert_eq!(pending, window.title == "show");
            assert!(!window.visible && !window.focused);
            assert_eq!(window.window_level, WindowLevel::Normal);
        }
        titles.sort_unstable();
        assert_eq!(titles, ["hide", "show"]);
    }

    #[test]
    fn activation_opt_in_preserves_host_windows() {
        let mut app = App::new();
        let primary = app
            .world_mut()
            .spawn((Window::default(), PrimaryWindow))
            .id();
        install(&mut app, Some(OsStr::new("true")));
        let secondary = app.world_mut().spawn(Window::default()).id();
        for entity in [primary, secondary] {
            let window = app.world().get::<Window>(entity).unwrap();
            assert!(window.focused && window.visible);
        }
    }

    #[test]
    fn leaves_fullscreen_to_winit() {
        let mut app = App::new();
        install(&mut app, None);
        let entity = app
            .world_mut()
            .spawn(Window {
                mode: WindowMode::BorderlessFullscreen(MonitorSelection::Primary),
                ..default()
            })
            .id();
        let window = app.world().get::<Window>(entity).unwrap();
        assert!(window.focused && window.visible);
    }
}
