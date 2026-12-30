//! Measures how fast Lug copies to and from the attached iPhone, checks
//! included, with a file of its own that is removed again: in the media
//! folder's Downloads, or, when an app is named, in that app's documents.
//!
//!     cargo run --release --example bench -- [megabytes] [app name]

use lug::afc;
use lug::device::Phone;
use lug::transfer::{self, Progress};
use lug::Error;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Instant;

fn main() {
    let folder = std::env::temp_dir().join(format!("lug-bench-{}", std::process::id()));
    let result = fs::create_dir_all(&folder).map_err(Error::from).and_then(|_| run(&folder));
    let _ = fs::remove_dir_all(&folder);
    if let Err(error) = result {
        eprintln!("bench: {error}");
        std::process::exit(1);
    }
}

/// Bytes that do not compress, so nothing on the way can cheat.
fn write_noise(path: &Path, megabytes: usize) -> lug::Result<()> {
    let mut file = fs::File::create(path)?;
    let mut piece = vec![0u8; 1 << 20];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for _ in 0..megabytes {
        for word in piece.chunks_exact_mut(8) {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            word.copy_from_slice(&x.to_le_bytes());
        }
        file.write_all(&piece)?;
    }
    Ok(())
}

fn run(folder: &Path) -> lug::Result<()> {
    let megabytes: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(256);
    let Some(phone) = Phone::first()? else {
        println!("no iPhone attached");
        return Ok(());
    };
    let app = match std::env::args().nth(2) {
        Some(name) => match phone.apps()?.into_iter().find(|app| app.name == name) {
            Some(app) => Some(app.id),
            None => {
                println!("no app called {name} shares its documents");
                return Ok(());
            }
        },
        None => None,
    };
    let line = || match &app {
        Some(id) => phone.documents(id),
        None => phone.media(),
    };
    println!("free on the phone: {:.1} GB", line()?.free_space()? as f64 / 1e9);

    let sent = folder.join("Lug speed test.tmp");
    write_noise(&sent, megabytes)?;
    let there = if app.is_some() { "/Documents" } else { "/Downloads" };
    let progress = Progress::default();
    let speed = |start: Instant| megabytes as f64 * 1.048576 / start.elapsed().as_secs_f64();

    let start = Instant::now();
    let name = transfer::upload(&line, &sent, there, &progress)?;
    println!("to the phone:   {:6.1} MB/s", speed(start));
    let remote = afc::join(there, &name);
    let start = Instant::now();
    let back = transfer::download_file(&line, &remote, &folder.join("back.tmp"), &progress);
    let down = speed(start);
    line()?.remove(&remote)?;
    let back = back?;
    println!("from the phone: {down:6.1} MB/s");
    println!("{}", if progress.is_checked() { "checked with the phone's own checksums" } else { "copied without the phone's checksums" });
    if fs::read(&sent)? != fs::read(&back)? {
        return Err(Error::Differs);
    }
    println!("what came back is what was sent");
    Ok(())
}
