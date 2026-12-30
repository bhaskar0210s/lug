//! One attached phone, and the connections Lug opens to it.

#[cfg(any(test, feature = "dev"))]
use crate::afc::standin::StandIn;
use crate::afc::Afc;
use crate::apps::{self, App, Icons};
use crate::lockdown::{self, Lockdown, Pairing};
use crate::plist::Value;
use crate::tls::Stream;
use crate::usbmux::{self, Device};
use crate::Result;
use std::sync::Arc;

const MEDIA: &str = "com.apple.afc";
const HOUSE_ARREST: &str = "com.apple.mobile.house_arrest";
const INSTALLATION: &str = "com.apple.mobile.installation_proxy";
const HOME_SCREEN: &str = "com.apple.springboardservices";

/// A phone this Mac is paired with. Cheap to clone; every connection made
/// from it is independent, so each thread can have its own.
#[derive(Clone)]
pub struct Phone {
    pub device: Device,
    pub name: String,
    way: Way,
}

/// How a phone is talked to.
#[derive(Clone)]
enum Way {
    /// Through the multiplexer, with what this Mac holds to prove the pairing.
    Paired(Arc<Pairing>),
    /// Not at all: a folder on this Mac stands in for it.
    #[cfg(any(test, feature = "dev"))]
    StandIn(StandIn),
}

/// Of the attached phones, the one to use: the first on a cable, else the
/// first seen over Wi-Fi.
pub fn pick(devices: &[Device]) -> Option<&Device> {
    devices.iter().find(|d| d.usb).or_else(|| devices.first())
}

/// Whether an attached phone is locked at this moment, in its own words.
pub fn is_locked(device: &Device) -> Result<bool> {
    let pairing = Pairing::load(&device.udid)?;
    let mut lockdown = Lockdown::connect(device)?;
    match lockdown.start_session(&pairing) {
        // It was not unlocked since it was started.
        Err(error) if error.needs_unlock() => return Ok(true),
        session => session?,
    };
    Ok(matches!(lockdown.value("PasswordProtected")?, Value::Bool(true)))
}

impl Phone {
    /// Finds the attached phone and proves the pairing to it.
    pub fn first() -> Result<Option<Phone>> {
        let devices = usbmux::devices()?;
        match pick(&devices) {
            Some(device) => Phone::open(device.clone()).map(Some),
            None => Ok(None),
        }
    }

    pub fn open(mut device: Device) -> Result<Phone> {
        let pairing = Pairing::load(&device.udid)?;
        let mut lockdown = Lockdown::connect(&device)?;
        lockdown.start_session(&pairing)?;
        let name = match lockdown.value("DeviceName") {
            Ok(Value::String(name)) => name,
            _ => "iPhone".to_string(),
        };
        if let Ok(Value::String(class)) = lockdown.value("DeviceClass") {
            device.is_ipad = class == "iPad";
        }
        Ok(Phone { device, name, way: Way::Paired(Arc::new(pairing)) })
    }

    /// A phone made of a folder, with the media folder in `Media` and the
    /// documents of each app in `Apps/<app>/Documents`.
    #[cfg(any(test, feature = "dev"))]
    pub fn stand_in(device: Device, name: &str, stand_in: StandIn) -> Phone {
        Phone { device, name: name.to_string(), way: Way::StandIn(stand_in) }
    }

    /// A new connection to one of the phone's services.
    fn service(&self, name: &str) -> Result<Stream> {
        match &self.way {
            Way::Paired(pairing) => lockdown::service(&self.device, pairing, name),
            #[cfg(any(test, feature = "dev"))]
            Way::StandIn(_) => Err(crate::Error::Service("NotThere".to_string())),
        }
    }

    /// A new connection to the media folder: the camera roll and the photo library's own files.
    pub fn media(&self) -> Result<Afc> {
        #[cfg(any(test, feature = "dev"))]
        if let Way::StandIn(stand_in) = &self.way {
            return Ok(stand_in.inside("Media").connect()?.without_checksums());
        }
        Ok(Afc::new(self.service(MEDIA)?).without_checksums())
    }

    /// The apps that share their documents.
    pub fn apps(&self) -> Result<Vec<App>> {
        #[cfg(any(test, feature = "dev"))]
        if let Way::StandIn(stand_in) = &self.way {
            let mut names = stand_in.connect()?.read_dir("/Apps")?;
            names.sort();
            return Ok(names.into_iter().map(|name| App { id: name.clone(), name }).collect());
        }
        apps::sharing_apps(self.service(INSTALLATION)?)
    }

    /// A new connection for fetching apps' icons.
    pub fn icons(&self) -> Result<Icons> {
        Ok(Icons::new(self.service(HOME_SCREEN)?))
    }

    /// A new connection to one app's documents.
    pub fn documents(&self, app: &str) -> Result<Afc> {
        #[cfg(any(test, feature = "dev"))]
        if let Way::StandIn(stand_in) = &self.way {
            return stand_in.inside(&format!("Apps/{app}")).connect();
        }
        apps::documents(self.service(HOUSE_ARREST)?, app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: u32, usb: bool) -> Device {
        Device { id, udid: format!("udid-{id}"), usb, is_ipad: false }
    }

    #[test]
    fn the_cable_wins_over_wifi() {
        assert_eq!(pick(&[device(1, false), device(2, true)]).map(|d| d.id), Some(2));
        assert_eq!(pick(&[device(1, false)]).map(|d| d.id), Some(1));
        assert_eq!(pick(&[]), None);
    }

    #[test]
    fn a_folder_can_stand_in_for_a_phone() {
        let root = std::env::temp_dir().join(format!("lug-test-{}-stand-in", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Media/DCIM/100APPLE")).unwrap();
        std::fs::create_dir_all(root.join("Apps/Reader/Documents")).unwrap();
        std::fs::write(root.join("Apps/Reader/Documents/a.txt"), b"abc").unwrap();
        let phone = Phone::stand_in(device(1, true), "Sample", StandIn::new(&root));
        assert_eq!(phone.media().unwrap().read_dir("/DCIM").unwrap(), ["100APPLE"]);
        let apps = phone.apps().unwrap();
        assert_eq!(apps.iter().map(|app| app.name.as_str()).collect::<Vec<_>>(), ["Reader"]);
        assert_eq!(phone.documents(&apps[0].id).unwrap().info("/Documents/a.txt").unwrap().size, 3);
        assert!(phone.icons().is_err());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_media_folder_is_never_asked_for_a_checksum() {
        let root = std::env::temp_dir().join(format!("lug-test-{}-spared", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for place in ["Media/DCIM/101TESTS", "Apps/Reader/Documents"] {
            std::fs::create_dir_all(root.join(place)).unwrap();
            std::fs::write(root.join(place).join("a.txt"), b"abc").unwrap();
        }
        let phone = Phone::stand_in(device(1, true), "Sample", StandIn::new(&root));
        let mut media = phone.media().unwrap();
        assert_eq!(media.checksum("/DCIM/101TESTS/a.txt", 0, 3).unwrap(), None);
        assert!(!media.holds_files());
        // The connection is still in step, and an app's documents have checksums.
        assert_eq!(media.info("/DCIM/101TESTS/a.txt").unwrap().size, 3);
        let mut documents = phone.documents("Reader").unwrap();
        assert!(documents.checksum("/Documents/a.txt", 0, 3).unwrap().is_some());
        assert!(documents.holds_files());
        std::fs::remove_dir_all(&root).unwrap();
    }
}
