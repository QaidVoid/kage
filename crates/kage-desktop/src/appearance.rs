//! The system's light or dark preference. On Linux it comes from the XDG
//! settings portal, and in a browser from `prefers-color-scheme`.
//!
//! Only an explicit dark preference is dark, and a desktop with no portal
//! reads as light. The first answer settles the color the window opens
//! with. Later changes reach the theme binding on a UI channel that wakes
//! the window.

#[cfg(target_os = "linux")]
use std::time::Duration;

#[cfg(target_os = "linux")]
use smudge::core::channel::UiSender;
#[cfg(any(target_os = "linux", target_arch = "wasm32"))]
use smudge::core::channel::channel;
#[cfg(any(target_os = "linux", target_arch = "wasm32"))]
use smudge::prelude::{RwSignal, Set};

#[cfg(target_os = "linux")]
const NAMESPACE: &str = "org.freedesktop.appearance";
#[cfg(target_os = "linux")]
const KEY: &str = "color-scheme";
/// How long the first read waits before it settles on light.
#[cfg(target_os = "linux")]
const FIRST_WAIT: Duration = Duration::from_millis(250);

/// Reads the system's dark preference once, for the window's first frame.
///
/// On a desktop it runs before any reactive runtime, on the main thread,
/// so it waits on a worker's answer with a short timeout rather than the
/// signal `follow` installs afterwards.
#[must_use]
pub fn system_dark_now() -> bool {
    #[cfg(target_os = "linux")]
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let _ = std::thread::Builder::new()
            .name("kage-appearance-first".to_owned())
            .spawn(move || {
                let _ = tx.send(read_portal().unwrap_or(false));
            });
        rx.recv_timeout(FIRST_WAIT).unwrap_or(false)
    }
    #[cfg(target_arch = "wasm32")]
    {
        dark_query().is_some_and(|query| query.matches())
    }
    #[cfg(not(any(target_os = "linux", target_arch = "wasm32")))]
    {
        false
    }
}

/// The browser's question whether the user prefers a dark page.
#[cfg(target_arch = "wasm32")]
fn dark_query() -> Option<web_sys::MediaQueryList> {
    web_sys::window()?
        .match_media("(prefers-color-scheme: dark)")
        .ok()?
}

/// Updates `dark` when the browser changes between light and dark, for as
/// long as the page is open.
#[cfg(target_arch = "wasm32")]
pub fn follow(dark: RwSignal<bool>) {
    use wasm_bindgen::{JsCast, closure::Closure};

    let Some(query) = dark_query() else { return };
    let sender = channel(move |value| dark.set(value));
    let asked = query.clone();
    let changed = Closure::<dyn FnMut()>::new(move || {
        let _ = sender.send(asked.matches());
    });
    query.set_onchange(Some(changed.as_ref().unchecked_ref()));
    changed.forget();
}

/// Wakes the window and updates `dark` when the portal changes appearance.
#[cfg(target_os = "linux")]
pub fn follow(dark: RwSignal<bool>) {
    let sender = channel(move |value| dark.set(value));
    let _ = std::thread::Builder::new()
        .name("kage-appearance".to_owned())
        .spawn(move || watch_portal(sender));
}

/// Reads the color scheme once from the settings portal.
#[cfg(target_os = "linux")]
fn read_portal() -> Option<bool> {
    let connection = zbus::blocking::Connection::session().ok()?;
    let proxy = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    )
    .ok()?;
    let value = proxy
        .call::<_, _, zbus::zvariant::OwnedValue>("ReadOne", &(NAMESPACE, KEY))
        .or_else(|_| proxy.call::<_, _, zbus::zvariant::OwnedValue>("Read", &(NAMESPACE, KEY)))
        .ok()?;
    Some(theme_of(&value))
}

/// Follows the portal's `SettingChanged` signal forever, sending each
/// color scheme to the UI thread.
#[cfg(target_os = "linux")]
fn watch_portal(sender: UiSender<bool>) {
    use zbus::zvariant::OwnedValue;

    let Ok(connection) = zbus::blocking::Connection::session() else {
        return;
    };
    let Ok(proxy) = zbus::blocking::Proxy::new(
        &connection,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.Settings",
    ) else {
        return;
    };
    let Ok(changes) = proxy.receive_signal("SettingChanged") else {
        return;
    };
    for message in changes {
        let Ok((namespace, key, value)) =
            message.body().deserialize::<(String, String, OwnedValue)>()
        else {
            continue;
        };
        if namespace == NAMESPACE && key == KEY && sender.send(theme_of(&value)).is_err() {
            return;
        }
    }
}

/// Whether a portal color-scheme value means dark. `1` is dark and `2` is
/// light; anything else, `0` included, leaves the choice to the user.
#[cfg(target_os = "linux")]
fn theme_of(value: &zbus::zvariant::OwnedValue) -> bool {
    u32::try_from(value.clone()).is_ok_and(|scheme| scheme == 1)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_portal_value_is_dark_only_for_one() {
        #[cfg(target_os = "linux")]
        {
            use zbus::zvariant::OwnedValue;
            let of = |scheme: u32| {
                let value = zbus::zvariant::Value::from(scheme);
                let owned: OwnedValue = value.try_into().expect("a u32 owns itself");
                super::theme_of(&owned)
            };
            assert!(of(1), "1 is dark");
            assert!(!of(2), "2 is light");
            assert!(!of(0), "no preference reads as light");
        }
    }
}
