//! Windows notifications with buttons (the tray balloon can't have any). The app registers a name and icon for
//! its notifications under HKCU (no shortcut or package needed), and a `fileconverter:` link so the buttons can
//! reach the window: clicking one starts `FileConverter.exe fileconverter:report`, which hands it to the window
//! that's already open.

use std::path::Path;

use winreg::enums::HKEY_CURRENT_USER;
use winreg::RegKey;

use crate::winutil;

pub const AUMID: &str = "JustSad42.FileConverter";

/// What a `fileconverter:` link asks for (anything else is ignored).
#[derive(Debug, PartialEq)]
pub enum Link {
    Report,
    History,
}

pub fn parse_link(arg: &str) -> Option<Link> {
    match arg.trim().trim_end_matches('/').to_ascii_lowercase().as_str() {
        "fileconverter:report" => Some(Link::Report),
        "fileconverter:history" => Some(Link::History),
        _ => None,
    }
}

fn register() -> std::io::Result<()> {
    let hkcu = RegKey::predef(HKEY_CURRENT_USER);
    let icon = crate::settings::config_dir().join("notification-icon.png");
    if !icon.exists() {
        if let Some(img) = crate::ui::icon_rgba(96) {
            let _ = std::fs::create_dir_all(crate::settings::config_dir());
            let _ = img.save(&icon);
        }
    }
    let (k, _) = hkcu.create_subkey(format!(r"Software\Classes\AppUserModelId\{AUMID}"))?;
    k.set_value("DisplayName", &"File Converter")?;
    k.set_value("IconUri", &icon.to_string_lossy().into_owned())?;
    let (p, _) = hkcu.create_subkey(r"Software\Classes\fileconverter")?;
    p.set_value("", &"URL:File Converter")?;
    p.set_value("URL Protocol", &"")?;
    let (c, _) = hkcu.create_subkey(r"Software\Classes\fileconverter\shell\open\command")?;
    c.set_value("", &format!("\"{}\" \"%1\"", winutil::exe_path().display()))?;
    Ok(())
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

fn toast_xml(title: &str, text: &str, report: bool) -> String {
    let actions = if report {
        r#"<actions><action content="Open report" activationType="protocol" arguments="fileconverter:report"/><action content="Undo…" activationType="protocol" arguments="fileconverter:history"/></actions>"#
    } else {
        ""
    };
    let launch = if report { r#" launch="fileconverter:report" activationType="protocol""# } else { "" };
    format!(r#"<toast{launch}><visual><binding template="ToastGeneric"><text>{}</text><text>{}</text></binding></visual>{actions}</toast>"#, esc(title), esc(text))
}

/// Show a notification; with a report, it gets Open report / Undo buttons. False if Windows refused (use the balloon).
pub fn show(title: &str, text: &str, report: Option<&Path>) -> bool {
    use windows::core::HSTRING;
    use windows::Data::Xml::Dom::XmlDocument;
    use windows::UI::Notifications::{ToastNotification, ToastNotificationManager};
    if register().is_err() {
        return false;
    }
    let r = (|| -> windows::core::Result<()> {
        unsafe {
            let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
        }
        let doc = XmlDocument::new()?;
        doc.LoadXml(&HSTRING::from(toast_xml(title, text, report.is_some())))?;
        let toast = ToastNotification::CreateToastNotification(&doc)?;
        ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from(AUMID))?.Show(&toast)
    })();
    r.is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_and_xml() {
        assert_eq!(parse_link("fileconverter:report"), Some(Link::Report));
        assert_eq!(parse_link("FileConverter:History/"), Some(Link::History));
        assert_eq!(parse_link("fileconverter:delete-everything"), None);
        let x = toast_xml("Done <&>", "Saved 2 GB", true);
        assert!(x.contains("Done &lt;&amp;&gt;") && x.contains("fileconverter:history"));
        assert!(!toast_xml("a", "b", false).contains("<actions>"));
    }
}
