//! The apps that share their documents, and the way into one app's documents.
//! These are the same apps the Finder lists under "Files" for a phone.

use crate::afc::Afc;
use crate::lockdown::{receive, send};
use crate::plist::Value;
use crate::tls::Stream;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct App {
    /// The bundle identifier, such as `com.example.reader`.
    pub id: String,
    /// The name under the app's icon.
    pub name: String,
}

/// Picks the apps that share documents out of one batch of a browse reply.
fn sharing_apps_in(batch: &[Value], apps: &mut Vec<App>) {
    for entry in batch {
        if entry.get("UIFileSharingEnabled").and_then(Value::bool) != Some(true) {
            continue;
        }
        let Some(id) = entry.str_at("CFBundleIdentifier") else { continue };
        let name = entry.str_at("CFBundleDisplayName").or_else(|| entry.str_at("CFBundleName")).unwrap_or(id);
        apps.push(App { id: id.to_string(), name: name.to_string() });
    }
}

/// The apps on the phone that share their documents, by name. `stream` is a
/// fresh connection to the installation service.
pub fn sharing_apps(mut stream: Stream) -> Result<Vec<App>> {
    let attributes = ["CFBundleIdentifier", "CFBundleDisplayName", "CFBundleName", "UIFileSharingEnabled"];
    let options = Value::dict([
        ("ApplicationType", "User".into()),
        ("ReturnAttributes", Value::Array(attributes.iter().map(|a| Value::from(*a)).collect())),
    ]);
    send(&mut stream, &Value::dict([("Command", "Browse".into()), ("ClientOptions", options)]))?;
    let mut apps = Vec::new();
    loop {
        let reply = receive(&mut stream)?;
        if let Some(name) = reply.str_at("Error") {
            return Err(Error::Service(name.to_string()));
        }
        if let Some(batch) = reply.get("CurrentList").and_then(Value::array) {
            sharing_apps_in(batch, &mut apps);
        }
        match reply.str_at("Status") {
            Some("Complete") => break,
            Some(_) => {}
            None => return Err(Error::Protocol("a list of apps without a status")),
        }
    }
    apps.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()).then_with(|| a.id.cmp(&b.id)));
    Ok(apps)
}

/// A connection to the service that draws the home screen, which hands out
/// the apps' icons.
pub struct Icons(Stream);

impl Icons {
    pub fn new(stream: Stream) -> Icons {
        Icons(stream)
    }

    /// An app's icon, as the bytes of a PNG file.
    pub fn png(&mut self, app: &str) -> Result<Vec<u8>> {
        send(&mut self.0, &Value::dict([("command", "getIconPNGData".into()), ("bundleId", app.into())]))?;
        let reply = receive(&mut self.0)?;
        match reply.get("pngData").and_then(Value::data) {
            Some(data) if !data.is_empty() => Ok(data.to_vec()),
            _ => Err(Error::Service("no icon for the app".to_string())),
        }
    }
}

/// The folder inside an app's file service that holds its documents.
pub const DOCUMENTS: &str = "/Documents";

/// Points a fresh connection to the house-arrest service at one app's
/// documents and returns it as a file service.
pub fn documents(mut stream: Stream, app: &str) -> Result<Afc> {
    send(&mut stream, &Value::dict([("Command", "VendDocuments".into()), ("Identifier", app.into())]))?;
    let reply = receive(&mut stream)?;
    if let Some(name) = reply.str_at("Error") {
        return Err(Error::Service(name.to_string()));
    }
    if reply.str_at("Status") != Some("Complete") {
        return Err(Error::Protocol("the app's documents were not handed over"));
    }
    Ok(Afc::new(stream))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_apps_that_share_documents_are_listed() {
        let batch = [
            Value::dict([
                ("CFBundleIdentifier", "com.example.reader".into()),
                ("CFBundleDisplayName", "Reader".into()),
                ("UIFileSharingEnabled", true.into()),
            ]),
            Value::dict([("CFBundleIdentifier", "com.example.game".into()), ("CFBundleDisplayName", "Game".into())]),
            Value::dict([
                ("CFBundleIdentifier", "com.example.closed".into()),
                ("UIFileSharingEnabled", false.into()),
            ]),
            Value::dict([
                ("CFBundleIdentifier", "com.example.plain".into()),
                ("CFBundleName", "Plain".into()),
                ("UIFileSharingEnabled", true.into()),
            ]),
            Value::dict([("CFBundleIdentifier", "com.example.bare".into()), ("UIFileSharingEnabled", true.into())]),
            Value::dict([("UIFileSharingEnabled", true.into())]),
        ];
        let mut apps = Vec::new();
        sharing_apps_in(&batch, &mut apps);
        let names: Vec<&str> = apps.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Reader", "Plain", "com.example.bare"]);
    }
}
