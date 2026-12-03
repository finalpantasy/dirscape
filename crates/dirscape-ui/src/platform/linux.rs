//! Linux: KDE blur-behind (Wayland `org_kde_kwin_blur` or the X11 `_KDE_NET_WM_BLUR_BEHIND_REGION`
//! property). Anywhere else the window stays transparent and the UI draws a tinted fallback.

use super::{GlassKind, GlassStatus};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use winit::window::Window;

pub fn apply(window: &Window, _kind: GlassKind, _dark: bool) -> GlassStatus {
    let (Ok(wh), Ok(dh)) = (window.window_handle(), window.display_handle()) else {
        return GlassStatus { os_blur: false, name: "no window handle", keep: None };
    };
    match (wh.as_raw(), dh.as_raw()) {
        (RawWindowHandle::Wayland(w), RawDisplayHandle::Wayland(d)) => match wayland_blur(d.display.as_ptr(), w.surface.as_ptr()) {
            Ok(keep) => GlassStatus { os_blur: true, name: "KDE blur (Wayland)", keep: Some(keep) },
            Err(why) => GlassStatus { os_blur: false, name: why, keep: None },
        },
        (RawWindowHandle::Xlib(w), _) => x11_blur(w.window as u32),
        (RawWindowHandle::Xcb(w), _) => x11_blur(w.window.get()),
        _ => GlassStatus { os_blur: false, name: "unknown display server", keep: None },
    }
}

fn x11_blur(window: u32) -> GlassStatus {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt, PropMode};
    use x11rb::wrapper::ConnectionExt as _;
    let fail = |name: &'static str| GlassStatus { os_blur: false, name, keep: None };
    let Ok((conn, _)) = x11rb::connect(None) else { return fail("cannot reach the X server") };
    let Ok(cookie) = conn.intern_atom(false, b"_KDE_NET_WM_BLUR_BEHIND_REGION") else { return fail("no blur atom") };
    let Ok(atom) = cookie.reply() else { return fail("no blur atom") };
    // An empty region means "blur the whole window".
    let empty: [u32; 0] = [];
    if conn.change_property32(PropMode::REPLACE, window, atom.atom, AtomEnum::CARDINAL, &empty).is_err() {
        return fail("cannot set the blur property");
    }
    let _ = conn.flush();
    // Compositors that do not know the property (everything but KWin) ignore it, so the tinted
    // fallback still has to look right: report blur as active only when KWin is the session.
    let kde = std::env::var("XDG_CURRENT_DESKTOP").map(|d| d.to_ascii_uppercase().contains("KDE")).unwrap_or(false);
    GlassStatus { os_blur: kde, name: if kde { "KDE blur (X11)" } else { "tinted fallback (X11)" }, keep: None }
}

mod wl {
    use wayland_client::globals::{GlobalListContents, registry_queue_init};
    use wayland_client::protocol::{wl_registry, wl_surface::WlSurface};
    use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
    use wayland_protocols_plasma::blur::client::{org_kde_kwin_blur::OrgKdeKwinBlur, org_kde_kwin_blur_manager::OrgKdeKwinBlurManager};

    struct State;

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(_: &mut Self, _: &wl_registry::WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<OrgKdeKwinBlurManager, ()> for State {
        fn event(_: &mut Self, _: &OrgKdeKwinBlurManager, _: <OrgKdeKwinBlurManager as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }
    impl Dispatch<OrgKdeKwinBlur, ()> for State {
        fn event(_: &mut Self, _: &OrgKdeKwinBlur, _: <OrgKdeKwinBlur as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
    }

    pub struct Held {
        _conn: Connection,
        _manager: OrgKdeKwinBlurManager,
        _blur: OrgKdeKwinBlur,
    }

    pub fn blur(display: *mut std::ffi::c_void, surface: *mut std::ffi::c_void) -> Result<Held, &'static str> {
        use wayland_backend::sys::client::{Backend, ObjectId};
        // SAFETY: both pointers come from winit's live Wayland window.
        let backend = unsafe { Backend::from_foreign_display(display.cast()) };
        let conn = Connection::from_backend(backend);
        let (globals, queue) = registry_queue_init::<State>(&conn).map_err(|_| "Wayland registry unavailable")?;
        let qh = queue.handle();
        let manager: OrgKdeKwinBlurManager =
            globals.bind(&qh, 1..=1, ()).map_err(|_| "compositor has no KDE blur protocol")?;
        let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }.map_err(|_| "bad surface")?;
        let surf = WlSurface::from_id(&conn, id).map_err(|_| "bad surface")?;
        let blur = manager.create(&surf, &qh, ());
        blur.commit();
        let _ = queue.flush();
        let _ = conn.flush();
        Ok(Held { _conn: conn, _manager: manager, _blur: blur })
    }
}

fn wayland_blur(display: *mut std::ffi::c_void, surface: *mut std::ffi::c_void) -> Result<Box<dyn std::any::Any>, &'static str> {
    wl::blur(display, surface).map(|h| Box::new(h) as Box<dyn std::any::Any>)
}
