# FastFiles

A fast, read-only file explorer for Windows, written in Rust with egui.
It cannot delete, move or rename anything.

    cargo run --release                         open your home folder
    cargo run --release -- C:\Renders D:\       one tab per folder

If linking fails with LNK1104, the project path is too long. Move the project
to a shorter one, such as `C:\dev\fastfiles`.

## Keys

| Key | Action |
| --- | --- |
| Any letter | Filter. Words can be in any order, `*.png` works, Esc clears |
| Enter, double-click | Open the folder, or the file in its default program |
| Alt+Left / Right / Up | Back / forward / parent folder (Backspace also goes back) |
| Ctrl+L | Type a path |
| Ctrl+T / Ctrl+W / Ctrl+Tab | New / close / next tab |
| F5 | Refresh |

## Sidebar

Home, Gallery and cloud folders, Quick access, This PC, Network and Linux, all read
from Windows. Click a section title to close it. Right-click a folder to pin or unpin it.
Pins are saved in `%APPDATA%\FastFiles\settings.json` and never change the Windows pins.
Network is only searched, and Linux only started, when you click it.

"This PC" and "Network" open pages of their own; the arrow in front only expands them.
The Network page shows what Windows network discovery finds. If a share needs a login,
the normal Windows login window opens. FastFiles never sees the password.

View > Yellow folders switches the folder color. The icons are in `assets/icons`.

## Image sequences

Three or more numbered images become one item, for example `frame_0001-0291.png`.
Select it to see and copy the missing frames. The "Sequences" button turns this off.
Numbers longer than 7 digits count as dates or ids, not as frames.

## Benchmark

    cargo run --release --bin bench -- gen C:\Temp\50k     create 50,000 test files
    cargo run --release --bin bench -- load C:\Temp\50k    loading only
    cargo run --release -- --bench C:\Temp\50k             in the real window
    cargo run --release --bin bench -- places network      what the sidebar finds in Windows
