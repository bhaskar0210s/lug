<p align="center"><img src="docs/icon.png" width="128" alt="Lug"></p>

<h1 align="center">Lug</h1>

<p align="center"><b>Drag photos, videos and files between your iPhone and your Mac.</b><br>
Plug the iPhone in and its gallery and its apps' files are in one window. Drag out to copy to the Mac, drag in to
copy to the iPhone.<br>
About 1.4 MB on disk, 29 MB of memory at launch and about 43 MB in use, no CPU while idle.</p>

<p align="center">
  <img src="docs/gallery-dark.png" width="430" alt="The gallery as a grid, in dark mode">
  <img src="docs/gallery-light.png" width="430" alt="The gallery as a grid, in light mode">
</p>

## What it does

Lug is a transfer tool and nothing more. Its window has two tabs, **Gallery** and **Files**, and each can be shown
as icons or as a list.

- **Gallery** is every photo and video in the iPhone's photo library that is stored on the phone, newest first. Show
  photos and videos, photos only or videos only, and sort each by date, name or size in either direction.
- **Files** is the apps on the iPhone that share their documents, the same ones the Finder lists for a phone, with
  the folders and files inside each.
- **Copy by dragging.** Drag photos or files out of the window to the desktop, a Finder folder or an app that takes
  files. Drag files from the Finder onto an app or a folder in Files to put them on the iPhone. **Copy to Folder…**
  (<kbd>⌘</kbd><kbd>S</kbd>) and **Add Files…** (<kbd>⌘</kbd><kbd>O</kbd>) do the same from the keyboard.
- **Fast.** Two files travel at a time, each on its own connection, in pieces of 4 MB that go straight between the
  cable and the disk. An iPhone 16, whose port is USB 2, measured about 38 MB/s to the Mac and 31 MB/s to the
  iPhone.
- **Whole items.** A Live Photo is copied with its video, and an edited photo with its original. Nothing is ever
  overwritten: a name that is taken gets a number added. A copy that is stopped
  (<kbd>⌘</kbd><kbd>.</kbd>) leaves no half-written file behind.
- **Delete from the iPhone** with <kbd>⌫</kbd>, <kbd>⌘</kbd><kbd>⌫</kbd> or a right-click. Lug asks first, in the
  strip at the bottom of the window: <kbd>Return</kbd> deletes, <kbd>Esc</kbd> cancels.
- **New Folder** (<kbd>⇧</kbd><kbd>⌘</kbd><kbd>N</kbd>) and **Rename** (<kbd>Return</kbd>) work in Files, with the
  name typed in place.
- **The list** has three columns: name, size and date created. Click a heading to sort by it.
- **The icon view** of Files opens a folder with a double click or <kbd>⌘</kbd><kbd>↓</kbd> and goes back with
  <kbd>⌘</kbd><kbd>↑</kbd>. Switch views with <kbd>⌥</kbd><kbd>⌘</kbd><kbd>1</kbd> and
  <kbd>⌥</kbd><kbd>⌘</kbd><kbd>2</kbd>, and tabs with <kbd>⌘</kbd><kbd>1</kbd> and <kbd>⌘</kbd><kbd>2</kbd>. Lug
  remembers the view of each tab.

<p align="center">
  <img src="docs/gallery-list-dark.png" width="430" alt="The gallery as a list with name, size and date created">
  <img src="docs/files-light.png" width="430" alt="The files of the apps on the iPhone, as a list">
</p>

<p align="center">
  <img src="docs/files-icons-dark.png" width="430" alt="A folder of an app, as icons">
  <img src="docs/delete-light.png" width="430" alt="The question before a delete, at the bottom of the window">
</p>

## What iOS doesn't allow

Lug does what an iPhone lets a Mac do over the cable, and a few things are outside that:

- **Photos can't be added to the photo library.** The gallery can be copied from and deleted from. To carry a
  picture to the iPhone, drop it into an app's folder in Files.
- **Deleting from the gallery is final.** The item does not go to Recently Deleted, and the iPhone has to be
  unlocked at that moment. Deleting in Files is final too.
- **Only apps that share their documents appear in Files.** The Files app's own "On My iPhone" storage and iCloud
  Drive are not reachable by cable.
- **The iPhone has to be unlocked once and trust the Mac.** Lug says which of the two it is waiting for.

## Private by design

- Lug makes no network connections. It talks to the iPhone through `usbmuxd`, the service macOS itself uses for
  attached phones, with the pairing made when you tapped Trust.
- Nothing from the phone is kept. Small pictures live in memory while the window shows them. To tell which photos
  are hidden or in Recently Deleted, Lug copies the photo library's index to a temporary file, reads a few columns
  and deletes the copy at once.
- Its preferences hold the window's place, the view of each tab and the folder its file panels last showed, and
  that is all.
- No accounts, no telemetry, no ads. Lug is free and open source under the MIT License.

## Install

Lug runs on Macs with Apple silicon, on macOS 27 or later. Install it with Homebrew:

```sh
brew install bhaskar0210s/tap/lug
```

Or without Homebrew, with one command in Terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/bhaskar0210s/lug/main/install.sh | sh
```

It downloads the latest release, checks it against the checksum published with it, installs it in Applications and
opens it. Either way, macOS opens Lug without any warning.

**Or download it:** get `Lug.dmg` from the [latest release](../../releases/latest), open it and drag Lug to
Applications. macOS checks apps downloaded in a browser with Apple, and Lug isn't notarized (that needs a paid
Apple developer account), so the first time you open it macOS says it can't verify that Lug is free of malware.
Choose **Done**, then open System Settings → Privacy & Security and click **Open Anyway** next to Lug. You only
need to do this once.

**Or build it yourself** with the Xcode command line tools (`xcode-select --install`) and
[Rust](https://rustup.rs):

```sh
git clone https://github.com/bhaskar0210s/lug.git
cd lug
make app    # builds build/Lug.app
```

## How it stays small

- **Native code only.** Rust and AppKit, with no web views and no frameworks on top of AppKit. The whole app is one
  binary of 1.3 MB.
- **It speaks to the phone itself.** The multiplexer, the lockdown service, the file service and the property lists
  they all use are about 3,400 lines in `src`, in place of a device library. The only code from outside is `rustls`
  (with `ring`) for the encrypted session and the `objc2` bindings to AppKit.
- **Views are made when they are first shown.** A tab that is only ever used as a grid never builds its list, and
  the other way round.
- **Small pictures stay small.** Only the cells on screen ask the phone for a picture, a cell that scrolls away takes
  its request back, and each picture is decoded off the main thread and cut to the square it is shown in.
- **One colour space.** Every picture and icon is brought to sRGB before it is drawn. Left alone, the system builds
  about 1.7 MB of conversion tables for each colour space it meets, and photos, edited photos and app icons each
  come with their own.
- **Copy buffers are borrowed.** The 4 MB pieces a copy moves through are mapped when a copy starts and unmapped
  when it ends, and macOS's cache of large freed blocks is turned off (`MallocLargeCache` in `Info.plist`), so a
  finished copy leaves nothing behind.
- **The camera framework waits.** Deleting from the photo library needs ImageCaptureCore, which is loaded at the
  first delete, not at launch.
- **The question before a delete is asked in the window's own status strip.** The system's alert was measured at
  8 to 10 MB that it never gives back.

Measured on a MacBook Pro with an M1 Pro, macOS 27.3 and an iPhone 16, with the window in full view on the built-in
display, using `footprint` (the number Activity Monitor shows): 29 MB ten seconds after launch, 40 MB once both tabs
have been shown in both views, and 43 MB from the fifth minute of a 30-minute run of copying, refreshing and
switching views to its end, and one minute after it. Idle, it uses 0.0% of a CPU. On disk the app is 1.4 MB; the
download is 770 KB as a disk image and 974 KB as a zip.

## Tested

- **80 unit tests** (`make test`) for the property lists, the messages to the multiplexer and to lockdown, the
  file service's packets, the listings, the rules for names and for what belongs to an item, and the window's
  place.
- **A copy test against a real iPhone**: the whole gallery is copied out, and a 24 MB file is sent into an app's
  documents, copied back, compared byte for byte and removed again.
- **A 30-minute run** on a real iPhone that switches tabs and views, refreshes, asks about a delete and cancels,
  copies the gallery to the Mac every three minutes and sends a 20 MB file to the phone and deletes it every five,
  with the memory footprint logged every minute. It reached 43 MB in the fifth minute and stayed there, every
  copy and delete finished, and `leaks` found no leaks at the end.
- **A gallery of 30,000 items** (sample data): listed half a second after launch, 61 MB as a grid and 67 MB as a
  list, and switching views and sorting stay instant.
- **The keyboard**: the arrow keys, renaming, the delete keys and the question before a delete (answered with
  <kbd>Return</kbd> and with <kbd>Esc</kbd>) are pressed as real key events in all four views, and so are the
  shortcuts for tabs, views, folders, Refresh, New Folder, Copy to Folder and Add Files.
- **The window** is checked in light and dark mode, and comes back where it was left on each of three displays.

## Development

```sh
make app        # build/Lug.app
make dmg        # build/Lug.dmg
make release    # build/Lug.zip, its checksum and build/Lug.dmg
make test       # unit tests
```

`src` is the part that talks to the phone: the multiplexer, lockdown, the encrypted session, the file service, the
gallery and file listings, and the copying. It knows nothing about windows. `src/ui` is the app. A build with
`--features dev` can show sample photos and files in place of a phone (`LUG_DEV=sample`), which is how the
screenshots here were made; see `src/ui/dev.rs`.

## License

[MIT](LICENSE). The licences of the libraries Lug is built with are in [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES).
