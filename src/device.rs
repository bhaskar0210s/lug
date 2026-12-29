//! One attached phone, and the connections Lug opens to it.

use crate::afc::Afc;
use crate::apps::{self, App, Icons};
use crate::lockdown::{self, Lockdown, Pairing};
use crate::plist::Value;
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
    pairing: Arc<Pairing>,
}

/// Of the attached phones, the one to use: the first on a cable, else the
/// first seen over Wi-Fi.
pub fn pick(devices: &[Device]) -> Option<&Device> {
    devices.iter().find(|d| d.usb).or_else(|| devices.first())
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

    pub fn open(device: Device) -> Result<Phone> {
        let pairing = Pairing::load(&device.udid)?;
        let mut lockdown = Lockdown::connect(&device)?;
        lockdown.start_session(&pairing)?;
        let name = match lockdown.value("DeviceName") {
            Ok(Value::String(name)) => name,
            _ => "iPhone".to_string(),
        };
        Ok(Phone { device, name, pairing: Arc::new(pairing) })
    }

    /// A new connection to the media folder: the camera roll and the photo library's own files.
    pub fn media(&self) -> Result<Afc> {
        Ok(Afc::new(lockdown::service(&self.device, &self.pairing, MEDIA)?))
    }

    /// The apps that share their documents.
    pub fn apps(&self) -> Result<Vec<App>> {
        apps::sharing_apps(lockdown::service(&self.device, &self.pairing, INSTALLATION)?)
    }

    /// A new connection for fetching apps' icons.
    pub fn icons(&self) -> Result<Icons> {
        Ok(Icons::new(lockdown::service(&self.device, &self.pairing, HOME_SCREEN)?))
    }

    /// A new connection to one app's documents.
    pub fn documents(&self, app: &str) -> Result<Afc> {
        apps::documents(lockdown::service(&self.device, &self.pairing, HOUSE_ARREST)?, app)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: u32, usb: bool) -> Device {
        Device { id, udid: format!("udid-{id}"), usb }
    }

    #[test]
    fn the_cable_wins_over_wifi() {
        assert_eq!(pick(&[device(1, false), device(2, true)]).map(|d| d.id), Some(2));
        assert_eq!(pick(&[device(1, false)]).map(|d| d.id), Some(1));
        assert_eq!(pick(&[]), None);
    }
}
