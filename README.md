<p align="center"><img src="docs/icon.png" width="128" alt="Lug"></p>

<h1 align="center">Lug</h1>

<p align="center"><b>Drag photos, videos and files between your iPhone or iPad and your Mac.</b><br>
Plug it in and its gallery and its apps' files are in one window. Drag out to copy to the Mac, drag in to copy to the
iPhone, also while it is locked. Up to 600 MB/s over USB 3, with copies checked against the original.<br>
About 1.7 MB on disk, 41 MB of memory at launch and 49 MB once every view was shown, no CPU while idle.</p>

<p align="center">
  <img src="docs/gallery-dark.png" width="430" alt="The gallery as a grid, in dark mode">
  <img src="docs/gallery-light.png" width="430" alt="The gallery as a grid in light mode, with the speed of a copy at the bottom">
</p>

## What it does

Lug is a transfer tool and nothing more. Its window has two tabs, **Gallery** and **Files**, and each can be shown
as icons or as a list. All of it works with an iPad too.

- **Gallery** is every photo and video that is stored on the iPhone, newest first, with those a computer synced to it.
  Show photos and videos, photos only or videos only, and sort each by date, name or size in either direction.
- **What you see is what you copy.** Every file is a row of its own, with its own name and size. When you edit a
  photo or a video, the iPhone keeps the original and saves the edited version beside it as a second, complete file,
  and Photos shows the two as one. Lug lists both, marked **Original** and **Edited**, and copies the one you drag. Only
  the photo and the short video of a Live Photo stay together.
- **Nothing is left out in silence.** The strip at the bottom says how many items are in the Hidden album, and how
  many are only in iCloud and so can't be copied from the iPhone.
- **Files** is the apps on the iPhone that share their documents, the same ones the Finder lists for a phone, with
  the folders and files inside each.
- **Copy to the Mac** by dragging photos or files out of the window to the desktop, a Finder folder or an app that
  takes files. **Copy to Folder…** (<kbd>⌘</kbd><kbd>S</kbd>) does the same from the keyboard.
- **Copy to the iPhone** by dropping files and folders on an app, or on a folder inside one, in Files. **Add Files…**
  (<kbd>⌘</kbd><kbd>O</kbd>) does the same from the keyboard. The **Gallery** takes nothing, because iOS lets no Mac add
  photos to it over the cable.
- **You see how fast it goes.** The strip at the bottom shows the speed of the last seconds, how much is copied and
  about how long the rest takes, and at the end the speed of the whole copy.
- **Delete from the iPhone** with <kbd>⌫</kbd>, <kbd>⌘</kbd><kbd>⌫</kbd> or a right-click. Lug asks first, in the
  strip at the bottom of the window: <kbd>Return</kbd> deletes, <kbd>Esc</kbd> cancels. The iPhone deletes all versions
  of a picture together, and the question says so. It has to be unlocked for a delete. When it is locked, Lug says so in
  a window that has to be closed, and nothing is deleted.
- **New Folder** (<kbd>⇧</kbd><kbd>⌘</kbd><kbd>N</kbd>) and **Rename** (<kbd>Return</kbd>) work in Files, with the
  name typed in place.
- **The list** has three columns: name, size and date created. Click a heading to sort by it.
- **The icon view** of Files opens a folder with a double click or <kbd>⌘</kbd><kbd>↓</kbd> and goes back with
  <kbd>⌘</kbd><kbd>↑</kbd>. Switch views with <kbd>⌥</kbd><kbd>⌘</kbd><kbd>1</kbd> and
  <kbd>⌥</kbd><kbd>⌘</kbd><kbd>2</kbd>, and tabs with <kbd>⌘</kbd><kbd>1</kbd> and <kbd>⌘</kbd><kbd>2</kbd>. Lug
  remembers the view of each tab.
- **Light or dark.** Lug follows the Mac's theme. The gear at the top right, or <kbd>⌘</kbd><kbd>,</kbd>, sets it to
  light or dark for good.

<p align="center">
  <img src="docs/gallery-list-dark.png" width="430" alt="The gallery as a list with name, size and date created">
  <img src="docs/files-light.png" width="430" alt="Files dragged onto an app in the list of files">
</p>

<p align="center">
  <img src="docs/files-icons-dark.png" width="430" alt="The apps that take files, as icons">
  <img src="docs/delete-light.png" width="430" alt="The question before a delete, at the bottom of the window">
</p>

## The iPhone may lock itself

Tap **Trust** once, and from then on the iPhone can lie there locked while you copy. A copy goes on in both directions
when it locks itself in the middle, a new one can be started while it is locked, and neither is slower for it.

- **To delete something, unlock it.** That goes for the gallery and for files. When the iPhone locks itself while
  pictures are being deleted, Lug stops there and says how many are gone.
- **After a restart**, and when it is plugged in after it has been locked for more than an hour, sometimes sooner, iOS
  lets no new connection in before it is unlocked once. One that is there already stays when it locks.

## How fast it is

One file of 10 GB through the window, checks included, with a locked iPad Pro with M1 on a USB 3 cable, the slowest of
four runs each:

| To the Mac | To the iPad |
|---|---|
| 564 MB/s | 589 MB/s |

Its whole gallery, 1,119 files with 17.5 GB, was on the Mac after 28 seconds. That was with a Mac that had nothing else
to do. While other apps were busy, the slowest run came to 464 MB/s.

One file of 125 GB was on the iPad after 5 min 54 s and back on the Mac after 3 min 51 s. The iPad took the first 65 GB
at up to 600 MB/s and the rest at about 280, probably because its storage can't write faster for long.

- **Several things at once.** Up to six files, or four parts of a large one, are on their way at the same time, each
  over a connection of its own.
- **A wide door.** macOS gives a program 8 KB of room to hand data to the service that talks to the iPhone. Lug asks
  for 1 MB.
- **The cable counts.** Over USB 2 about 40 MB/s are possible, whatever the app, and the cable that comes with an iPhone
  is a USB 2 cable. The Pro models since the iPhone 15 Pro and many iPads are faster with a USB 3 cable.

## No file is changed on the way

- **Copies are checked.** A file travels in parts of 64 MB, and what differs is copied again. A file that can't be
  made to match is not kept.
  - Of files in apps, the iPhone's own checksum of every part is compared with what was read or written on the Mac.
  - Photos and videos are read back from the Mac's disk and compared with the fingerprint that the iPhone's photo
    library has of the original. The files it has none of, such as the short video of a Live Photo, are read from the
    iPhone a second time.
  - The strip says “Copied and checked” only when that was done. It says “Copied” when an iPhone gives no checksums, or
    when a photo or video of more than 64 MB has no fingerprint.
- **A real name means a whole file.** Until it is complete, a file has a hidden name and a folder is called
  “(incomplete)”.
- **Nothing is overwritten.** A name that is taken gets a number added.
- **A pulled cable is no loss.** The copy waits, says so, and goes on when the iPhone is back. A copy that is stopped
  (<kbd>⌘</kbd><kbd>.</kbd>) leaves no half-written file behind, and quitting in the middle of one asks first.
- **What went wrong is told.** A file that could not be copied is named with the reason, and the rest goes on. When
  the room on the other side is too small, nothing is started.

## Only what you chose is deleted

- **A picture is known by its identity**, the number the iPhone's photo library gives it and no other one has. Its name,
  size and fingerprint have to match as well.
- **The iPhone is asked twice.** Lug reads the iPhone's own list right before a delete, and just before each file goes
  it asks once more what that file is. If anything is different by then, the file stays.
- **When in doubt, it stays.** What can't be told apart from another picture for certain is not touched, and Lug says
  how many pictures that was.
- **“Deleted” means gone.** When it is done, Lug reads the iPhone's list again, and only what is no longer on it counts.

## What iOS doesn't allow

Lug does what an iPhone lets a Mac do over the cable, and a few things are outside that:

- **Photos can't be added to the photo library by cable.** Put them into an app under Files instead. From there the
  iPhone's own Files app can save them to Photos: open the app's folder, select them, tap Share and then Save.
- **Deleting from the gallery is final.** The item does not go to Recently Deleted. Deleting in Files is final too.
- **Photos a computer synced to the iPhone can't be deleted from here.** Only another sync takes them off.
- **Only apps that share their documents appear in Files.** The Files app's own "On My iPhone" storage and iCloud
  Drive are not reachable by cable.
- **The iPhone has to trust the Mac**, once. Lug says when it is waiting for that, or for the iPhone to be unlocked.

## Private by design

- Lug makes no network connections. It talks to the iPhone through `usbmuxd`, the service macOS itself uses for
  attached phones, with the pairing made when you tapped Trust. Everything goes over the cable.
- Nothing from the phone is kept. Small pictures live in memory while the window shows them. To tell which photos
  are hidden or in Recently Deleted, and what their copies have to match, Lug copies the photo library's index to a
  temporary file, reads a few columns and deletes the copy at once. Files that another app only hands over when they
  are dropped, such as pictures dragged out of Photos, wait in a temporary folder until they are copied, and are
  deleted then.
- Its preferences hold the window's place, the theme, the view of each tab, what the gallery shows and in which order,
  and the folder its file panels last showed, and that is all.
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
  binary of 1.5 MB.
- **It speaks to the phone itself.** The multiplexer, the lockdown service, the file service, the camera protocol's
  messages and the listings built on them are about 6,000 lines in `src`, in place of a device library. The only code
  from outside is `rustls` (with `ring`) for the encrypted session and the `objc2` bindings to AppKit.
- **Views are made when they are first shown.** A tab that is only ever used as a grid never builds its list, and
  the other way round.
- **Small pictures stay small.** Only the cells on screen ask the phone for a picture, a cell that scrolls away takes
  its request back, and each picture is decoded off the main thread and cut to the square it is shown in.
- **One colour space.** Every picture and icon is brought to sRGB before it is drawn. Left alone, the system builds
  about 1.7 MB of conversion tables for each colour space it meets, and photos, edited photos and app icons each
  come with their own.
- **Copy buffers are borrowed.** The pieces of 1 MB a copy moves through are mapped when a copy starts and unmapped
  when it ends, and macOS's cache of large freed blocks is turned off (`MallocLargeCache` in `Info.plist`), so a
  finished copy leaves nothing behind. Memory does not grow with the size of a file.
- **The camera framework waits.** The way into the photo library leads through ImageCaptureCore. It is loaded with the
  first delete, not at launch, and only carries the messages. What they say is worked out in Lug itself.
- **The question before a delete is asked in the window's own status strip.** The system's alert was measured at
  8 to 10 MB that it never gives back.

Measured on a MacBook Pro with an M1 Pro, macOS 27.3.1 and a locked iPad Pro with 996 photos and videos, with the
window in full view on the built-in display, using `footprint` (the number Activity Monitor shows): 41 MB ten seconds
after launch, with the gallery as a grid or as a list, and 49 MB at most once both tabs have been shown in both views.
Copying a file of 10 GB peaked at 41 MB with the list of files in view, and copying the whole gallery at 53 MB. Idle,
it uses 0.0% of a CPU. On disk the app is 1.7 MB; the download is 851 KB as a disk image and 1.1 MB as a zip.

## Tested

This version was tested with an iPad Pro with M1 and an iPhone 16. Earlier builds were tried with an iPhone 15 Pro Max as
well. Other models with iOS 27 should behave the same; older versions of iOS have not been tried.

- **175 unit tests** (`make test`) for the property lists, the messages to the multiplexer, to lockdown and to the
  photo library, the file service's packets, the copying with its checks, the listings, the rules for names, for what
  belongs to an item and for which files a delete is about, and the window's place.
- **A file of 125 GB** onto the iPad and back, with only 1 GB left on the Mac's disk each time: the same bytes before
  and after. The same with 10 GB, many times over.
- **A whole gallery**: all 1,119 files of an iPad (17.5 GB) copied out in one go, and each compared with the original
  by reading that a second time. 996 of them had a fingerprint in the photo library, and every one of those matched.
- **7,000 small files** in folders, onto the iPad and back: the same files.
- **What can go wrong**, with a folder in place of a phone that is as slow, as full or as unreliable as it is told to
  be: the cable pulled in the middle of 10 GB in both directions, a cable of 4 MB/s, an iPhone and a Mac with too
  little room, disks formatted as exFAT, FAT32 and HFS+, a file that is too large for FAT32, names that differ only in
  capitals, two pictures of one name, 4,000 photos, files another app only promises, and quitting in the middle of a
  copy.
- **Deleting from the gallery**: 135 test pictures on the iPad, photos, screenshots and videos, in eight goes of 1 to 40.
  After each, the chosen ones were gone and no others. During one of 60, the iPad was taken to be locked: Lug stopped,
  said that 15 were deleted, and 15 were. A Live Photo was only rehearsed on an iPhone, up to the request itself: the
  files found on the iPhone's own list are its photo and its video and no others. An edited picture was only deleted
  from the made-up phones below.
- **Which files a delete is about**, on more than a million made-up phones: some change their list while it is read,
  give files other numbers, refuse or break off, and have pictures that look alike. None lost a picture that was not
  chosen. `make test` tries 2,800 of them.
- **Deleting from a locked device**: the window about it comes up at once, tried in the gallery of an iPhone and in Files
  of an iPad, and nothing is deleted.
- **A run of five minutes** that drops files on an app every few seconds, goes through both tabs in both views and
  opens the settings each time round: all 50 copies complete and checked, memory level between 59 and 72 MB, and no
  leaks found by `leaks` at the end.
- **A gallery of 30,000 items** (sample data): 49 MB as a grid and 45 MB as a list, 56 MB at most once both tabs have
  been shown in both views.
- **The keyboard**: the arrow keys, renaming, the delete keys, the question before a delete (answered with
  <kbd>Return</kbd> and with <kbd>Esc</kbd>) and the settings are pressed as real key events, and so are the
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
screenshots here were made, or use a folder as one (`LUG_DEV_PHONE=<folder>`); see `src/ui/dev.rs`.

## License

[MIT](LICENSE). The licences of the libraries Lug is built with are in [THIRD-PARTY-NOTICES](THIRD-PARTY-NOTICES).
