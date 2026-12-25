# FastFiles

A fast file explorer for Windows, written in Rust with [egui](https://github.com/emilk/egui).

> **Beta.** FastFiles is new and has only been used on one PC so far, with Windows 11.
> It can move, rename and delete files, so keep a backup of anything important, and please
> report problems under Issues.

![Grid view with previews, a Blender file and an image sequence](screenshots/grid.png)

## Features

- Tabs, folder tree, clickable address bar, back and forward
- List and grid view. Folders and thumbnails load in the background.
- A Home page with your quick access folders, recent files and favorites
- Real app icons, thumbnails for images and videos, and previews of `.blend`, Photoshop (PSD),
  DPX and camera RAW files
- **Image sequences:** `frame_0001-0291.png` is shown as one item, with a list of missing frames
- **Photo viewer:** double-click a photo to see it large. Zoom with the mouse wheel, move,
  rotate and go to the next one. Zoomed in, you see every pixel.
- **Quick preview:** press Space to see a photo, a video's picture or a text file large.
  Sequences play, with a timeline that shows the missing frames. Numbered phone and camera
  photos are shown one by one.
- Filter while typing, sorting, and groups by date or month
- Search in all subfolders, with results while it runs and a Stop button
- Copy, move, rename and delete through Windows itself, with the Recycle Bin and undo (Ctrl+Z)
- Drag and drop between folders, tabs, windows and Windows Explorer
- A sidebar with your pinned folders, cloud folders, drives, network and WSL
- A Gallery with all your photos and videos by month, using the date they were taken
- Opens the way you left it: window, tabs, view and sorting
- Several windows (Ctrl+N). With two screens, the new one opens on the other screen.
- Dark theme, and a real black one for OLED screens (View > Black background)

| List with date groups | Right-click menu | This PC |
| --- | --- | --- |
| ![List view grouped by date](screenshots/list.png) | ![Right-click menu](screenshots/right-click-menu.png) | ![This PC with its drives](screenshots/this-pc.png) |

The files, drives and places in these pictures are made up.

## Install

You need 64-bit Windows 10 or 11. It has only been tested on Windows 11.

Download one of these from the [Releases](https://github.com/Hzkoh/FastFiles/releases) page:

- **`…-setup.exe`** installs FastFiles for your user, without administrator rights.
- **`…-portable.zip`** needs no installation. Unpack it and start `fastfiles.exe`.

The files are not signed, so Windows may warn you about an unknown publisher. You can compare
the file with `SHA256SUMS.txt` in PowerShell:

    Get-FileHash .\FastFiles-1.0.0-beta-windows-x64-setup.exe

Both versions keep their settings in the folder `%APPDATA%\FastFiles`: your settings, open
tabs and favorites, and the dates of your photos. Uninstalling does not remove it.

## Keys

| Key | Action |
| --- | --- |
| Any letter | Filter. Words can be in any order, `*.png` works, Esc clears |
| Enter in the search box | Search in all subfolders |
| Enter, double-click | Open the folder, the photo in the viewer, or the file in its default program |
| Alt+Left / Right / Up | Back / forward / parent folder (Backspace also goes back) |
| Space | Preview. F11 fills the screen, Space or Esc closes |
| Left / Right, or < / > in the preview | Previous / next picture, or frame of a sequence |
| Up / Down in the preview | Previous / next file |
| P in the preview | Play or pause a sequence |
| Mouse wheel, + / - in the preview | Zoom. 0 shows all, 1 is the real size, double-click switches |
| Right-click or Ctrl+C in the preview | Copy the photo, to paste it as a file or as a picture |
| R in the preview | Rotate, only on the screen |
| Enter in the preview | Open in the default program |
| Ctrl+L | Type a path |
| Ctrl+N | New window |
| Ctrl+T / Ctrl+W / Ctrl+Tab | New / close / next tab |
| F5 | Refresh |
| Ctrl+C / Ctrl+X / Ctrl+V | Copy, cut and paste files, also to and from Windows Explorer |
| Ctrl+Shift+C | Copy the path as text |
| Ctrl+Z | Undo the last file action |
| Ctrl+A / F2 / Ctrl+Shift+N | Select all / rename / new folder |
| Delete / Shift+Delete | Recycle Bin / delete permanently, after a question |
| Alt+Enter | Properties |

## Good to know

- Where there is no Recycle Bin, such as on a NAS or in WSL, FastFiles asks first and says
  that deleting is permanent.
- Pinning a folder in FastFiles does not change your Windows pins.
- The network is only searched, and WSL only started, when you click it.
- If a network folder needs a login, the normal Windows login window opens. FastFiles never
  sees the password.
- Three or more numbered images become a sequence. The "Sequences" button turns this off.
- View > Open photos in FastFiles turns the photo viewer off, so that double-click opens the
  default program again.
- `fastfiles.exe photo.jpg` opens a photo in the viewer, so you can also choose FastFiles
  under "Open with" in Windows.
- View > FastFiles icons switches from app icons to the built-in ones.

## Known problems

- Searching the network can take about 30 seconds. Windows itself needs that long.
- Photos that are only online, for example in OneDrive, are not downloaded to read their date.
  The Gallery uses the date they were last changed instead. The same goes for photos that do
  not say when they were taken.
- Search looks at file names, not inside files.
- The preview shows one picture of a video, and does not play it. GIFs open in their default
  program, because the viewer does not move them.
- Rotating a photo is not saved.
- Changes such as a new pin show up in other open windows once you switch to them.
- Camera RAW previews were only tested with real files from Canon (CR3). Other cameras and DPX
  were only tested with small files made for the test.
- Not tested yet: a real USB stick, deleting on a real NAS, two screens with different
  scaling, and Windows 10.

## Speed

Measured with version 1.0.0-beta in the real window, on a Ryzen 7 7700X with a Radeon
RX 9070 XT, Windows 11 and a 240 Hz screen:

| Folder with 50,000 files | Typical | Worst |
| --- | --- | --- |
| Click to files on screen (15 times) | 29 ms | 33 ms |
| Time between frames while loading | 4.2 ms | 5.1 ms |
| Time between frames, scrolling the grid with thumbnails | 4.2 ms | 5.3 ms |
| Filter keystroke to result | 8.3 ms | 8.5 ms |

Earlier runs took up to 38 ms, depending on what else the PC was doing. Memory: 121 MB with
an empty window, 211 MB at the highest point of this test.

The preview played PNG sequences in 1920 × 1080 and in 3840 × 2160 at a steady 24 pictures per
second. While it is open it uses up to about 500 MB more memory.

Windows already had the folder in memory, so the first time after a restart is slower. How
much slower was not measured. To repeat the test:

    cargo run --release --bin bench -- gen C:\Temp\50k
    cargo run --release -- --bench C:\Temp\50k

## Build

You need [Rust](https://rustup.rs) and the Visual Studio Build Tools with "Desktop development
with C++".

    git clone https://github.com/Hzkoh/FastFiles
    cd FastFiles
    cargo run --release
    cargo test

If linking fails with LNK1104, the project path is too long. Use a shorter one, such as
`C:\dev\FastFiles`.

`scripts\release.ps1` makes the zip, the installer and the checksums. It needs
[Inno Setup 6](https://jrsoftware.org/isinfo.php). After changing dependencies, run
`python scripts\licenses.py` first.

FastFiles draws with OpenGL. `fastfiles.exe --dx12` uses DirectX 12 instead.

## License

[MIT](LICENSE). The licenses of the Rust crates inside the exe are in
[THIRD-PARTY-LICENSES.txt](THIRD-PARTY-LICENSES.txt).
