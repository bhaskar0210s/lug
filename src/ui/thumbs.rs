//! Fetches the gallery's small pictures from the phone, in the order the
//! cells came on screen. A cell that leaves the screen takes its request back.

use super::on_main;
use super::picture::Picture;
use super::session;
use lug::gallery;
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::thread;

struct Request {
    generation: u64,
    index: usize,
    folder: String,
}

static QUEUE: Mutex<VecDeque<Request>> = Mutex::new(VecDeque::new());
static WAKE: Condvar = Condvar::new();

/// Asks for the picture of gallery item `index`, stored in `folder` on the phone.
pub fn want(generation: u64, index: usize, folder: &str) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).push_back(Request { generation, index, folder: folder.to_string() });
    WAKE.notify_one();
}

/// Takes back a request that has not been served yet.
pub fn forget(generation: u64, index: usize) {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).retain(|r| r.generation != generation || r.index != index);
}

/// Takes back every request, when the gallery is read again.
pub fn forget_all() {
    QUEUE.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

/// Starts the thread that serves the requests. `side` is the size, in
/// pixels, of the square the pictures are decoded to.
pub fn start(side: usize) {
    thread::spawn(move || {
        loop {
            let request = {
                let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    match queue.pop_front() {
                        Some(request) => break request,
                        None => queue = WAKE.wait(queue).unwrap_or_else(|e| e.into_inner()),
                    }
                }
            };
            if !session::is_current(request.generation) {
                continue;
            }
            #[cfg(feature = "dev")]
            if super::dev::is_sample() {
                let picture = Picture::decode(&super::dev::picture(&request.folder), side);
                on_main(move |shell| shell.gallery.picture_arrived(request.generation, request.index, &request.folder, picture, true));
                continue;
            }
            let fetched = session::with_media(|afc| gallery::thumbnail(afc, &request.folder));
            // `missing` tells a picture the phone does not have from one that could not be fetched this time.
            let (picture, missing) = match fetched {
                Ok(Some(data)) => (Picture::decode(&data, side), true),
                Ok(None) => (None, true),
                Err(_) => (None, false),
            };
            on_main(move |shell| shell.gallery.picture_arrived(request.generation, request.index, &request.folder, picture, missing));
        }
    });
}
