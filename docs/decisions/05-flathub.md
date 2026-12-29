# 5. Getting apps from Flathub

**Decided:** the server runs the ordinary `flatpak` program to fetch an app and its runtime,
and stores both as one release.

Fetching with `ostree` alone is refused by Flathub (403), and pretending to be another program
would be wrong. `flatpak` also checks the signatures.

- The app and its runtime are kept together, so an app never changes because of an update to
  something else. Equal files are stored once.
- The graphics drivers come from the runtime's own GL extension, not from the PC.
- `flatpak` needs room for a second copy while it imports.
