//! Hands things to the platform: a URL or file to the system's default
//! app, a text to a file the user picks, and an audio clip to whatever
//! plays it. The shell draws no player, so the native build writes a clip to a temp file and opens
//! it, and the browser build plays it through an audio element.

/// Whether `target` is a link for a browser or a mail program, the only
/// ones to open from a text a model wrote.
pub(crate) fn is_web_link(target: &str) -> bool {
    let target = target.to_ascii_lowercase();
    ["https://", "http://", "mailto:"]
        .iter()
        .any(|scheme| target.starts_with(scheme))
}

/// Opens the web link `url` in a new tab.
#[cfg(target_arch = "wasm32")]
pub(crate) fn open_link(url: &str) {
    let opened = web_sys::window()
        .map(|window| window.open_with_url_and_target_and_features(url, "_blank", "noopener"));
    if let Some(Err(error)) = opened {
        crate::warn(&format!("{url} did not open: {error:?}"));
    }
}

/// Opens the web link `url` in the browser of the system.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open_link(url: &str) {
    open(url.as_ref());
}

/// Opens `target`, a URL or a file path, with the system's default app
/// and does not wait for it. No shell reads `target`, so a link cannot
/// carry a command.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn open(target: &std::ffi::OsStr) {
    let program = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    if let Err(error) = std::process::Command::new(program).arg(target).spawn() {
        crate::warn(&format!("{} did not open: {error}", target.display()));
    }
}

/// Saves `text` where the user says, offering `name`, and returns the path
/// it went to, or `None` when the user thought better of it. On a system
/// with no file dialog it goes to the downloads folder.
///
/// # Errors
///
/// Returns why the file could not be written.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn save(name: &str, text: &str) -> Result<Option<String>, String> {
    let path = match crate::ui::images::pick_target("Save the conversation", name) {
        Ok(None) => return Ok(None),
        Ok(Some(path)) => path,
        Err(_) => unused(&downloads()?, name),
    };
    std::fs::write(&path, text).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Some(path.display().to_string()))
}

/// The user's downloads folder, or the home folder when there is none.
#[cfg(not(target_arch = "wasm32"))]
fn downloads() -> Result<std::path::PathBuf, String> {
    let home = std::env::home_dir().ok_or("there is no home folder to save to")?;
    let downloads = home.join("Downloads");
    Ok(if downloads.is_dir() { downloads } else { home })
}

/// `name` in `dir`, numbered when such a file is there already.
#[cfg(not(target_arch = "wasm32"))]
fn unused(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let (stem, extension) = name.rsplit_once('.').unwrap_or((name, "txt"));
    let numbered = (2..).map(|n| dir.join(format!("{stem}-{n}.{extension}")));
    std::iter::once(dir.join(name))
        .chain(numbered)
        .find(|path| !path.exists())
        .unwrap_or_else(|| dir.join(name))
}

/// Has the browser download `text` as `name`. The browser shows where it
/// went, so no path comes back.
///
/// # Errors
///
/// Returns what the browser refused.
#[cfg(target_arch = "wasm32")]
pub(crate) fn save(name: &str, text: &str) -> Result<Option<String>, String> {
    use wasm_bindgen::JsCast as _;

    let download = || -> Result<(), wasm_bindgen::JsValue> {
        let parts = js_sys::Array::of1(&text.into());
        let blob = web_sys::Blob::new_with_str_sequence(&parts)?;
        let url = web_sys::Url::create_object_url_with_blob(&blob)?;
        let document = web_sys::window()
            .and_then(|window| window.document())
            .ok_or("the page has no document")?;
        let link: web_sys::HtmlElement = document.create_element("a")?.dyn_into()?;
        link.set_attribute("href", &url)?;
        link.set_attribute("download", name)?;
        link.click();
        web_sys::Url::revoke_object_url(&url)
    };
    download().map_err(|error| format!("the browser refused the download: {error:?}"))?;
    Ok(None)
}

/// Plays the clip whose bytes are `data` in base64, of type `mime`,
/// with the system's default player. The file is named by the clip's
/// content, so playing it again reuses it.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn play(mime: &str, data: &str) {
    use base64::Engine as _;
    use sha2::Digest as _;

    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(data) else {
        crate::warn("the clip's data is damaged, so it was not played");
        return;
    };
    let digest = hex::encode(sha2::Sha256::digest(&bytes));
    let extension = kage_core::audio::extension_for(mime).unwrap_or("bin");
    let path = std::env::temp_dir().join(format!("kage-clip-{}.{extension}", &digest[..16]));
    if let Err(error) = std::fs::write(&path, &bytes) {
        crate::warn(&format!("cannot write {}: {error}", path.display()));
        return;
    }
    open(path.as_os_str());
}

/// Plays the clip whose bytes are `data` in base64, of type `mime`,
/// through an audio element the page does not show.
#[cfg(target_arch = "wasm32")]
pub(crate) fn play(mime: &str, data: &str) {
    let src = format!("data:{mime};base64,{data}");
    match web_sys::HtmlAudioElement::new_with_src(&src) {
        Ok(audio) => {
            if let Err(error) = audio.play() {
                crate::warn(&format!("the clip did not play: {error:?}"));
            }
        }
        Err(error) => crate::warn(&format!("the clip did not play: {error:?}")),
    }
}
