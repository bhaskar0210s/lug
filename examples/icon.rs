//! Draws the app's icon and writes it as PNG files, one for each size an
//! icon set needs. The Makefile turns the set into `Lug.icns`.
//!
//!     cargo run --release --example icon -- <folder>.iconset
//!
//! The picture: a phone and a window, joined by a cable.

use std::ffi::{c_char, c_void, CString};
use std::ptr::{null, null_mut};

type Ref = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy)]
struct Point {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Size {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rect {
    origin: Point,
    size: Size,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGColorSpaceCreateDeviceRGB() -> Ref;
    fn CGBitmapContextCreate(data: *mut c_void, width: usize, height: usize, bits: usize, row: usize, space: Ref, info: u32) -> Ref;
    fn CGBitmapContextCreateImage(context: Ref) -> Ref;
    fn CGContextScaleCTM(context: Ref, x: f64, y: f64);
    fn CGContextSaveGState(context: Ref);
    fn CGContextRestoreGState(context: Ref);
    fn CGContextSetRGBFillColor(context: Ref, red: f64, green: f64, blue: f64, alpha: f64);
    fn CGContextSetRGBStrokeColor(context: Ref, red: f64, green: f64, blue: f64, alpha: f64);
    fn CGContextSetLineWidth(context: Ref, width: f64);
    fn CGContextBeginPath(context: Ref);
    fn CGContextMoveToPoint(context: Ref, x: f64, y: f64);
    fn CGContextAddLineToPoint(context: Ref, x: f64, y: f64);
    fn CGContextClosePath(context: Ref);
    fn CGContextAddPath(context: Ref, path: Ref);
    fn CGContextFillPath(context: Ref);
    fn CGContextStrokePath(context: Ref);
    fn CGContextClip(context: Ref);
    fn CGContextSetShadowWithColor(context: Ref, offset: Size, blur: f64, color: Ref);
    fn CGContextDrawLinearGradient(context: Ref, gradient: Ref, start: Point, end: Point, options: u32);
    fn CGGradientCreateWithColorComponents(space: Ref, components: *const f64, locations: *const f64, count: usize) -> Ref;
    fn CGColorCreate(space: Ref, components: *const f64) -> Ref;
    fn CGPathCreateWithRoundedRect(rect: Rect, corner_width: f64, corner_height: f64, transform: *const c_void) -> Ref;
}

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    fn CGImageDestinationCreateWithURL(url: Ref, kind: Ref, count: usize, options: Ref) -> Ref;
    fn CGImageDestinationAddImage(destination: Ref, image: Ref, properties: Ref);
    fn CGImageDestinationFinalize(destination: Ref) -> bool;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFStringCreateWithCString(allocator: Ref, text: *const c_char, encoding: u32) -> Ref;
    fn CFURLCreateWithFileSystemPath(allocator: Ref, path: Ref, style: isize, is_directory: bool) -> Ref;
    fn CFRelease(object: Ref);
}

const UTF8: u32 = 0x0800_0100;
/// `kCGImageAlphaPremultipliedLast`.
const RGBA: u32 = 1;

fn text(value: &str) -> Ref {
    let value = CString::new(value).expect("no zero byte in the text");
    // SAFETY: the pointer is a C string that lives for the call.
    unsafe { CFStringCreateWithCString(null_mut(), value.as_ptr(), UTF8) }
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
    Rect { origin: Point { x, y }, size: Size { width, height } }
}

/// The outline of the icon's body on a canvas of 1024: a square whose
/// corners turn gradually, as the system's own icons' do.
unsafe fn body(context: Ref) {
    const CENTRE: f64 = 512.0;
    const HALF: f64 = 412.0;
    const POWER: f64 = 5.0;
    CGContextBeginPath(context);
    for step in 0..720 {
        let angle = step as f64 / 720.0 * std::f64::consts::TAU;
        let (sin, cos) = angle.sin_cos();
        let x = CENTRE + HALF * cos.signum() * cos.abs().powf(2.0 / POWER);
        let y = CENTRE + HALF * sin.signum() * sin.abs().powf(2.0 / POWER);
        if step == 0 {
            CGContextMoveToPoint(context, x, y);
        } else {
            CGContextAddLineToPoint(context, x, y);
        }
    }
    CGContextClosePath(context);
}

/// Draws the icon at `pixels` by `pixels` and returns it as an image.
unsafe fn draw(pixels: usize) -> Ref {
    let space = CGColorSpaceCreateDeviceRGB();
    let context = CGBitmapContextCreate(null_mut(), pixels, pixels, 8, 0, space, RGBA);
    assert!(!context.is_null(), "no drawing context");
    let scale = pixels as f64 / 1024.0;
    CGContextScaleCTM(context, scale, scale);
    let black = |alpha: f64| CGColorCreate(space, [0.0, 0.0, 0.0, alpha].as_ptr());

    // The body, with the soft shadow the system's icons stand on.
    CGContextSaveGState(context);
    let shade = black(0.28);
    CGContextSetShadowWithColor(context, Size { width: 0.0, height: -10.0 * scale }, 22.0 * scale, shade);
    CGContextSetRGBFillColor(context, 0.06, 0.55, 0.58, 1.0);
    body(context);
    CGContextFillPath(context);
    CGContextRestoreGState(context);
    CFRelease(shade);

    // Its colour: sea green at the top, running into a deeper blue-green.
    CGContextSaveGState(context);
    body(context);
    CGContextClip(context);
    let colours = [0.22, 0.83, 0.70, 1.0, 0.03, 0.47, 0.57, 1.0];
    let gradient = CGGradientCreateWithColorComponents(space, colours.as_ptr(), null(), 2);
    CGContextDrawLinearGradient(context, gradient, Point { x: 512.0, y: 924.0 }, Point { x: 512.0, y: 100.0 }, 0);
    CFRelease(gradient);
    CGContextRestoreGState(context);

    // The phone, the cable and the window, in white, a little above the body.
    CGContextSaveGState(context);
    let shade = black(0.20);
    CGContextSetShadowWithColor(context, Size { width: 0.0, height: -8.0 * scale }, 18.0 * scale, shade);
    CGContextSetRGBFillColor(context, 1.0, 1.0, 1.0, 1.0);
    let phone = CGPathCreateWithRoundedRect(rect(214.0, 342.0, 176.0, 340.0), 46.0, 46.0, null());
    CGContextAddPath(context, phone);
    CGContextFillPath(context);
    CFRelease(phone);
    let cable = CGPathCreateWithRoundedRect(rect(372.0, 494.0, 120.0, 36.0), 0.0, 0.0, null());
    CGContextAddPath(context, cable);
    CGContextFillPath(context);
    CFRelease(cable);
    CGContextSetRGBStrokeColor(context, 1.0, 1.0, 1.0, 1.0);
    CGContextSetLineWidth(context, 36.0);
    let window = CGPathCreateWithRoundedRect(rect(490.0, 384.0, 306.0, 256.0), 48.0, 48.0, null());
    CGContextAddPath(context, window);
    CGContextStrokePath(context);
    CFRelease(window);
    CGContextRestoreGState(context);
    CFRelease(shade);

    // The fine parts. Below 64 pixels they would only blur the picture.
    if pixels >= 64 {
        // Six pictures in the window.
        CGContextSetRGBFillColor(context, 1.0, 1.0, 1.0, 0.92);
        for index in 0..6 {
            let (column, row) = ((index % 3) as f64, (index / 3) as f64);
            let tile = rect(533.0 + column * 80.0, 442.0 + row * 80.0, 60.0, 60.0);
            let path = CGPathCreateWithRoundedRect(tile, 13.0, 13.0, null());
            CGContextAddPath(context, path);
            CGContextFillPath(context);
            CFRelease(path);
        }
        // The phone's camera.
        CGContextSetRGBFillColor(context, 0.08, 0.60, 0.60, 1.0);
        let camera = CGPathCreateWithRoundedRect(rect(274.0, 636.0, 56.0, 18.0), 9.0, 9.0, null());
        CGContextAddPath(context, camera);
        CGContextFillPath(context);
        CFRelease(camera);
    }

    let image = CGBitmapContextCreateImage(context);
    CFRelease(context);
    CFRelease(space);
    image
}

unsafe fn write(image: Ref, path: &str) {
    let (path, kind) = (text(path), text("public.png"));
    let url = CFURLCreateWithFileSystemPath(null_mut(), path, 0, false);
    let destination = CGImageDestinationCreateWithURL(url, kind, 1, null_mut());
    assert!(!destination.is_null(), "the folder cannot be written to");
    CGImageDestinationAddImage(destination, image, null_mut());
    assert!(CGImageDestinationFinalize(destination), "the picture could not be written");
    for object in [destination, url, kind, path] {
        CFRelease(object);
    }
}

fn main() {
    let folder = std::env::args().nth(1).expect("the folder to write the icon set into");
    std::fs::create_dir_all(&folder).expect("the folder can be made");
    // The names an icon set has to use: points, and `@2x` for twice the pixels.
    let files = [
        (16, "16x16"),
        (32, "16x16@2x"),
        (32, "32x32"),
        (64, "32x32@2x"),
        (128, "128x128"),
        (256, "128x128@2x"),
        (256, "256x256"),
        (512, "256x256@2x"),
        (512, "512x512"),
        // No 1024: it would be half of the icon file's size, for a size
        // only shown when an icon fills a quarter of the screen.
    ];
    for (pixels, name) in files {
        // SAFETY: every object made is released, and the pointers passed are live for the calls.
        unsafe {
            let image = draw(pixels);
            write(image, &format!("{folder}/icon_{name}.png"));
            CFRelease(image);
        }
    }
}
