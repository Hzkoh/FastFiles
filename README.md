# FastFiles

A fast file explorer for Windows, written in Rust with egui.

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
| Ctrl+C / Ctrl+X / Ctrl+V | Copy, cut and paste files, also to and from Windows Explorer |
| Ctrl+Shift+C | Copy the path as text |
| Ctrl+Z | Undo the last file action |
| Ctrl+A / F2 / Ctrl+Shift+N | Select all / rename / new folder |
| Delete / Shift+Delete | Recycle Bin / delete permanently, after a question |
| Alt+Enter | Properties |

## File actions

Copy, move, rename and delete go through the Windows `IFileOperation` API. Windows asks
before a file is overwritten and shows its own progress window. Where there is no Recycle
Bin, such as on a NAS or in Linux, FastFiles asks first and says that it is permanent.
"Show more options" loads the classic Windows menu, in the background.

Gallery shows the photos and videos of your Pictures and Videos folders by month, using
the date a file was last changed.

## Sidebar

Home, Gallery and cloud folders, Quick access, This PC, Network and Linux, all read
from Windows. Click a section title to close it. Right-click a folder to pin or unpin it.
Pins are saved in `%APPDATA%\FastFiles\settings.json` and never change the Windows pins.
Network is only searched, and Linux only started, when you click it.

"This PC" and "Network" open pages of their own; the arrow in front only expands them.
The Network page shows what Windows network discovery finds. If a share needs a login,
the normal Windows login window opens. FastFiles never sees the password.

Files show the icons of Windows and its programs. View > FastFiles icons switches to the
built-in ones, which are also used for folders, drives, .zip, .rar and .7z, and when
Windows has only a blank page. .blend files show the picture saved inside, and in the
grid folders show a photo that is directly inside.

View > Yellow folders switches the folder color. The icons are in `assets/icons`.

## Groups

Sort > Group by puts headings between the items: Today, Yesterday, Earlier this week and
so on, or one per month. Click a heading to close or open it. Downloads starts grouped
with the newest first, like in Windows; other folders share one setting. The first day
of the week comes from the Windows region settings.

## Image sequences

Three or more numbered images become one item, for example `frame_0001-0291.png`.
Select it to see and copy the missing frames. The "Sequences" button turns this off.
Numbers longer than 7 digits count as dates or ids, not as frames.

## Benchmark

    cargo run --release --bin bench -- gen C:\Temp\50k     create 50,000 test files
    cargo run --release --bin bench -- load C:\Temp\50k    loading only
    cargo run --release -- --bench C:\Temp\50k             in the real window
    cargo run --release --bin bench -- places network      what the sidebar finds in Windows

## Drawing

The window is drawn with OpenGL. `fastfiles.exe --dx12` uses DirectX 12 instead, to compare.
