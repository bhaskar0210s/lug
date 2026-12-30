//! Prints what Lug can see on the attached iPhone: its name, the gallery,
//! and the apps that share documents. With a folder as its argument it also
//! copies the newest gallery item there.
//!
//!     cargo run --example probe [folder]

use lug::device::Phone;
use lug::gallery::{self, Kind};
use lug::transfer::{self, Progress};
use lug::{apps, library};
use std::path::PathBuf;
use std::time::Instant;

fn main() {
    if let Err(e) = run() {
        eprintln!("probe: {e}");
        std::process::exit(1);
    }
}

fn run() -> lug::Result<()> {
    let start = Instant::now();
    let Some(phone) = Phone::first()? else {
        println!("no iPhone attached");
        return Ok(());
    };
    println!("phone: {} ({}) after {:?}", phone.name, if phone.device.usb { "cable" } else { "Wi-Fi" }, start.elapsed());

    let step = Instant::now();
    let mut media = phone.media()?;
    println!("media service open after {:?}; free space {} MB", step.elapsed(), media.free_space()? / 1_000_000);

    let step = Instant::now();
    let folders = gallery::scan(&mut media)?;
    let (files, edits) = folders.iter().fold((0, 0), |sum, folder| (sum.0 + folder.files.len(), sum.1 + folder.edits.len()));
    println!("{} folders: {files} files, {edits} edited pictures, listed in {:?}", folders.len(), step.elapsed());

    let step = Instant::now();
    let attrs = match library::fetch(&mut media) {
        Ok(attrs) => {
            println!("library: {} entries, read in {:?}", attrs.len(), step.elapsed());
            Some(attrs)
        }
        Err(e) => {
            println!("library: not readable ({e}); showing every file");
            None
        }
    };
    let listing = gallery::build(&folders, attrs.as_ref());
    let items = &listing.items;
    let count = |kind: Kind| items.iter().filter(|i| i.kind == kind).count();
    println!(
        "gallery: {} items ({} photos, {} Live Photos, {} videos), {} MB, {} more only in iCloud",
        items.len(),
        count(Kind::Photo),
        count(Kind::Live),
        count(Kind::Video),
        items.iter().map(|i| i.size()).sum::<u64>() / 1_000_000,
        listing.elsewhere
    );
    for item in items.iter().take(5) {
        let thumbnail = gallery::thumbnail(&mut media, &item.thumbnail())?.map(|t| t.len()).unwrap_or(0);
        let files: Vec<String> = item.files.iter().map(|f| format!("{} {}", f.name, f.size)).collect();
        println!("  {:?} taken {:.0}, thumbnail {} bytes: {}", item.kind, item.taken, thumbnail, files.join(", "));
    }

    if let Some(folder) = std::env::args().nth(1).map(PathBuf::from) {
        if let Some(item) = items.first() {
            let step = Instant::now();
            let progress = Progress::default();
            let first = transfer::unique_path(&folder, &item.files[0].name)?;
            let written = transfer::download_item(&|| phone.media(), &item.files, &first, &progress)?;
            let seconds = step.elapsed().as_secs_f64();
            println!("copied {} files, {} MB in {seconds:.2} s ({:.1} MB/s)", written.len(), item.size() / 1_000_000, item.size() as f64 / 1e6 / seconds);
            for problem in progress.problems() {
                println!("  not copied: {problem}");
            }
        }
    }

    let step = Instant::now();
    let apps = phone.apps()?;
    println!("apps that share documents: {} (listed in {:?})", apps.len(), step.elapsed());
    let step = Instant::now();
    match phone.icons() {
        Ok(mut icons) => {
            for app in &apps {
                match icons.png(&app.id) {
                    Ok(png) => println!("  icon of {}: {} bytes, PNG {}", app.name, png.len(), png.starts_with(b"\x89PNG")),
                    Err(e) => println!("  icon of {}: {e}", app.name),
                }
            }
            println!("icons in {:?}", step.elapsed());
        }
        Err(e) => println!("no icon service: {e}"),
    }
    for app in &apps {
        let step = Instant::now();
        let listing = phone.documents(&app.id).and_then(|mut d| d.read_dir(apps::DOCUMENTS));
        match listing {
            Ok(names) => println!("  {} ({}): {} items in {:?}", app.name, app.id, names.len(), step.elapsed()),
            Err(e) => println!("  {} ({}): {e}", app.name, app.id),
        }
    }
    Ok(())
}
