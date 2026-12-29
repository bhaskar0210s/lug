//! Small pictures for the gallery. They are decoded away from the main
//! thread and cut to the square they are shown in, so the grid costs little
//! memory and scrolling never waits for a decode.
//!
//! Every picture is brought to sRGB here. The system builds about 1.7 MB of
//! conversion tables for each colour space it is asked to put on screen, and
//! photos, edited photos and app icons each come with one of their own.

use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_app_kit::NSImage;
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSData, NSDictionary, NSNumber, NSPoint, NSRect, NSSize, NSString};
use std::ffi::c_void;
use std::ptr::{null_mut, NonNull};

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    static kCGImageSourceCreateThumbnailFromImageAlways: &'static NSString;
    static kCGImageSourceCreateThumbnailWithTransform: &'static NSString;
    static kCGImageSourceThumbnailMaxPixelSize: &'static NSString;
    fn CGImageSourceCreateWithData(data: &NSData, options: Option<&NSDictionary<NSString, AnyObject>>) -> *mut c_void;
    fn CGImageSourceCreateThumbnailAtIndex(
        source: NonNull<c_void>,
        index: usize,
        options: Option<&NSDictionary<NSString, AnyObject>>,
    ) -> *mut c_void;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGImageGetWidth(image: NonNull<c_void>) -> usize;
    fn CGImageGetHeight(image: NonNull<c_void>) -> usize;
    static kCGColorSpaceSRGB: &'static NSString;
    fn CGColorSpaceCreateWithName(name: &NSString) -> *mut c_void;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bits_per_component: usize,
        bytes_per_row: usize,
        space: *mut c_void,
        bitmap_info: u32,
    ) -> *mut c_void;
    fn CGContextSetInterpolationQuality(context: NonNull<c_void>, quality: i32);
    fn CGContextDrawImage(context: NonNull<c_void>, rect: NSRect, image: NonNull<c_void>);
    fn CGBitmapContextCreateImage(context: NonNull<c_void>) -> *mut c_void;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(object: NonNull<c_void>);
}

/// `kCGImageAlphaNoneSkipFirst | kCGBitmapByteOrder32Little`: the layout the screen uses.
const OPAQUE_BGRX: u32 = 6 | (2 << 12);
/// `kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little`: the same, with see-through parts.
const CLEAR_BGRA: u32 = 2 | (2 << 12);
/// `kCGInterpolationHigh`.
const INTERPOLATION_HIGH: i32 = 3;

/// A reference this code owns, released when it goes out of scope.
struct Owned(NonNull<c_void>);

impl Owned {
    fn new(pointer: *mut c_void) -> Option<Owned> {
        NonNull::new(pointer).map(Owned)
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the pointer holds the one reference this value owns.
        unsafe { CFRelease(self.0) };
    }
}

/// A decoded picture (a `CGImage`), owned.
pub struct Picture(Owned);

// SAFETY: a CGImage cannot be changed once made, and CoreFoundation counts
// its references atomically, so it may be handed to and dropped on any thread.
unsafe impl Send for Picture {}

/// Where an image of `width` by `height` has to be drawn so that it fills a
/// square of `side`, centred, with what does not fit cut off evenly.
fn fill(width: usize, height: usize, side: usize) -> (f64, f64, f64, f64) {
    let (w, h, side) = (width.max(1) as f64, height.max(1) as f64, side as f64);
    let scale = side / w.min(h);
    let (dw, dh) = (w * scale, h * scale);
    ((side - dw) / 2.0, (side - dh) / 2.0, dw, dh)
}

impl Picture {
    /// Decodes image data into an upright square of `side` pixels that the
    /// image fills. `None` when the data is not an image.
    pub fn decode(data: &[u8], side: usize) -> Option<Picture> {
        Self::decode_as(data, side, OPAQUE_BGRX)
    }

    /// The same for an app's icon, whose corners are see-through.
    pub fn decode_icon(data: &[u8], side: usize) -> Option<Picture> {
        Self::decode_as(data, side, CLEAR_BGRA)
    }

    fn decode_as(data: &[u8], side: usize, layout: u32) -> Option<Picture> {
        if side == 0 {
            return None;
        }
        autoreleasepool(|_| {
            let data = NSData::with_bytes(data);
            // SAFETY: NSData is the same object as a CFData, and no options are passed.
            let source = Owned::new(unsafe { CGImageSourceCreateWithData(&data, None) })?;
            let yes = NSNumber::new_bool(true);
            // Twice the side leaves enough pixels on the shorter edge of anything up to 2:1.
            let size = NSNumber::new_usize(side * 2);
            // SAFETY: the three keys are constant strings exported by ImageIO.
            let keys: [&NSString; 3] = unsafe {
                [kCGImageSourceCreateThumbnailFromImageAlways, kCGImageSourceCreateThumbnailWithTransform, kCGImageSourceThumbnailMaxPixelSize]
            };
            let values: [&AnyObject; 3] = [&yes, &yes, &size];
            let options = NSDictionary::from_slices(&keys, &values);
            // SAFETY: the source is live; the result is null or an image this code then owns.
            let image = Owned::new(unsafe { CGImageSourceCreateThumbnailAtIndex(source.0, 0, Some(&options)) })?;
            // SAFETY: the image is live.
            let (width, height) = unsafe { (CGImageGetWidth(image.0), CGImageGetHeight(image.0)) };
            if width == 0 || height == 0 {
                return None;
            }
            // SAFETY: the name is a constant string exported by CoreGraphics; the colour
            // space is created, used for the context and released.
            let space = Owned::new(unsafe { CGColorSpaceCreateWithName(kCGColorSpaceSRGB) })?;
            // SAFETY: a null data pointer asks for memory owned by the context.
            let context = Owned::new(unsafe { CGBitmapContextCreate(null_mut(), side, side, 8, 0, space.0.as_ptr(), layout) })?;
            let (x, y, w, h) = fill(width, height, side);
            // SAFETY: the context and the image are live.
            let square = unsafe {
                CGContextSetInterpolationQuality(context.0, INTERPOLATION_HIGH);
                CGContextDrawImage(context.0, NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)), image.0);
                CGBitmapContextCreateImage(context.0)
            };
            Owned::new(square).map(Picture)
        })
    }

    /// The picture as the object a layer takes for its contents.
    pub fn object(&self) -> &AnyObject {
        // SAFETY: every CoreFoundation object can be used as an Objective-C object.
        unsafe { self.0 .0.cast::<AnyObject>().as_ref() }
    }

    /// The picture as an image for a control, shown `points` wide and high.
    pub fn image(&self, points: f64) -> Retained<NSImage> {
        // SAFETY: the pointer is a live CGImage, which is what the type stands for.
        let image = unsafe { self.0 .0.cast::<CGImage>().as_ref() };
        NSImage::initWithCGImage_size(NSImage::alloc(), image, NSSize::new(points, points))
    }

    /// How many pixels wide the picture is. It is as high.
    pub fn side(&self) -> usize {
        // SAFETY: the image is live.
        unsafe { CGImageGetWidth(self.0 .0) }
    }

    #[cfg(test)]
    fn size(&self) -> (usize, usize) {
        // SAFETY: the image is live.
        unsafe { (CGImageGetWidth(self.0 .0), CGImageGetHeight(self.0 .0)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wide_image_is_cut_at_the_sides() {
        assert_eq!(fill(640, 360, 180), (-70.0, 0.0, 320.0, 180.0));
    }

    #[test]
    fn a_tall_image_is_cut_at_top_and_bottom() {
        assert_eq!(fill(360, 640, 180), (0.0, -70.0, 180.0, 320.0));
    }

    #[test]
    fn a_square_image_fills_exactly() {
        assert_eq!(fill(500, 500, 236), (0.0, 0.0, 236.0, 236.0));
    }

    #[test]
    fn data_that_is_no_image_gives_nothing() {
        assert!(Picture::decode(b"not an image", 64).is_none());
        assert!(Picture::decode(&[], 64).is_none());
        assert!(Picture::decode(b"\xFF\xD8\xFF\xE0 cut short", 64).is_none());
    }

    #[test]
    fn an_image_becomes_a_square_of_the_asked_side() {
        // A 3 by 2 pixel image in the simplest format there is (BMP, 24 bits, rows padded to 4 bytes).
        let mut bmp = Vec::new();
        bmp.extend_from_slice(b"BM");
        bmp.extend_from_slice(&(54u32 + 24).to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&54u32.to_le_bytes());
        bmp.extend_from_slice(&40u32.to_le_bytes());
        bmp.extend_from_slice(&3i32.to_le_bytes());
        bmp.extend_from_slice(&2i32.to_le_bytes());
        bmp.extend_from_slice(&1u16.to_le_bytes());
        bmp.extend_from_slice(&24u16.to_le_bytes());
        bmp.extend_from_slice(&[0; 4]);
        bmp.extend_from_slice(&24u32.to_le_bytes());
        bmp.extend_from_slice(&[0; 16]);
        for _row in 0..2 {
            bmp.extend_from_slice(&[0, 0, 255, 0, 255, 0, 255, 0, 0, 0, 0, 0]);
        }
        let picture = Picture::decode(&bmp, 64).expect("a bitmap decodes");
        assert_eq!(picture.size(), (64, 64));
        let icon = Picture::decode_icon(&bmp, 32).expect("a bitmap decodes as an icon");
        assert_eq!(icon.size(), (32, 32));
        assert_eq!(icon.image(16.0).size(), NSSize::new(16.0, 16.0));
    }
}
