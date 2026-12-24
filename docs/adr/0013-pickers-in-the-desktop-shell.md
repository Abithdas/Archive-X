# 0013. Folder and file pickers open in the desktop shell, not in the backend

**Status:** accepted, not done yet (migration plan D10).

**Context.** Three routes open a folder picker from the Python backend with tkinter:
- `POST /api/settings/storage/browse` (the new data folder, `web/routes_experience.py`);
- `POST /api/settings/folder-picker` and `POST /api/operations/automation/pick-folder` (`web/routes_telegram.py`).

A backend that opens windows needs a GUI toolkit in the server process, has to keep the dialog on top of the app window itself, and refuses when the request did not come from this PC. Rust has no tkinter, and the backend should not open windows at all. The desktop shell already has the Tauri dialog plugin (`tauri-plugin-dialog`, used for messages and updates).

**Decision.**
- The web app opens pickers through the Tauri dialog plugin, inside the desktop window, and sends the chosen path to the backend as an ordinary field.
- The three routes are not ported to Rust. They stay in Python until the web app no longer calls them, then they are removed.
- In a plain browser (development and tests) there is no picker; the page asks for the path as text, as it already does when the picker is unavailable.

**Consequences.**
- One fewer reason for the backend to run on the desktop session's GUI thread.
- The path still reaches the backend from the request, so the backend keeps checking it as it does now: that is the folder the owner chose, on their own PC.
- The picker's title and starting folder move from the route to the page.
