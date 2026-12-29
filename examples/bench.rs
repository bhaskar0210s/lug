//! Measures copy speed to and from the attached iPhone, with a scratch file
//! that is removed again: in the media folder's Downloads, or, when an app
//! is named, in that app's documents.
//!
//!     cargo run --release --example bench -- [megabytes] [app name]

use lug::afc::Mode;
use lug::device::Phone;
use lug::Error;
use std::time::Instant;

const IN_MEDIA: &str = "/Downloads/.speed-test.tmp";
const IN_DOCUMENTS: &str = "/Documents/.speed-test.tmp";

fn main() -> lug::Result<()> {
    let megabytes: usize = std::env::args().nth(1).and_then(|a| a.parse().ok()).unwrap_or(128);
    let Some(phone) = Phone::first()? else {
        eprintln!("no iPhone attached");
        std::process::exit(1);
    };
    let app = match std::env::args().nth(2) {
        Some(name) => match phone.apps()?.into_iter().find(|app| app.name == name) {
            Some(app) => Some(app.id),
            None => {
                eprintln!("no app called {name} shares its documents");
                std::process::exit(1);
            }
        },
        None => None,
    };
    let connect = || match &app {
        Some(id) => phone.documents(id),
        None => phone.media(),
    };
    let scratch = if app.is_some() { IN_DOCUMENTS } else { IN_MEDIA };
    let mut afc = connect()?;
    println!("free on the phone: {:.1} GB", afc.free_space()? as f64 / 1e9);

    // Bytes that do not compress, so nothing on the way can cheat.
    let mut data = vec![0u8; megabytes << 20];
    let mut x = 0x2545_F491_4F6C_DD1Du64;
    for word in data.chunks_exact_mut(8) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        word.copy_from_slice(&x.to_le_bytes());
    }

    let _ = afc.remove(scratch);
    let mut back = vec![0u8; data.len()];
    for chunk in [64 << 10, 256 << 10, 1 << 20, 4 << 20, 16 << 20] {
        let result: lug::Result<(f64, f64)> = (|| {
            let start = Instant::now();
            let handle = afc.open(scratch, Mode::Write)?;
            for piece in data.chunks(chunk) {
                afc.write(handle, piece)?;
            }
            afc.close(handle)?;
            let up = megabytes as f64 * 1.048576 / start.elapsed().as_secs_f64();

            let start = Instant::now();
            let handle = afc.open(scratch, Mode::Read)?;
            let mut filled = 0;
            while filled < back.len() {
                let end = (filled + chunk).min(back.len());
                let n = afc.read(handle, &mut back[filled..end])?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            afc.close(handle)?;
            let down = megabytes as f64 * 1.048576 / start.elapsed().as_secs_f64();
            if filled != data.len() || back != data {
                return Err(Error::Protocol("the bytes read back differ from the bytes written"));
            }
            Ok((up, down))
        })();
        match result {
            Ok((up, down)) => println!("chunk {:>6} KiB: to the phone {up:6.1} MB/s, from the phone {down:6.1} MB/s", chunk >> 10),
            Err(error) => {
                println!("chunk {:>6} KiB: {error}", chunk >> 10);
                // A refused request can leave the connection out of step; start a new one.
                afc = connect()?;
            }
        }
        let _ = afc.remove(scratch);
    }
    Ok(())
}
