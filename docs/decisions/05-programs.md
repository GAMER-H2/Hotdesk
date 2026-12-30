# 5. Apps are the programs of the server

**Decided:** the server is an ordinary Arch Linux system. PCs run the programs installed there, from
wherever they came. Before, apps were Flatpaks from Flathub.

People know how to install programs on Linux, and the server is theirs. A second way, with a list of its
own, only limited what they could run.

- A PC mounts `/usr`, `/etc` and `/opt` of the server, read-only, and an app sees them in place of those
  of the PC. So it doesn't matter what the PC has installed.
- The server looks for changes every 2 seconds, and waits while `pacman` works. It cuts and hashes files
  when they are first asked for, not all in advance.
- An app that runs keeps the files it started with. The server gives them a second name in a folder only
  `root` can enter, so an update takes no space for files that stay, and can't break it.
- The graphics drivers come from the server too. Mesa has those for AMD and Intel. The one from NVIDIA has to match
  the kernel of the PC, so it would have to come from there.
- Files that not everyone may read, such as `/etc/shadow`, are never sent.
- Apps aren't locked in as they were with Flatpak. They can do what their login can, like on any PC.
- `paru` is there for the AUR, because without a helper that takes many steps. It is built from the AUR itself.
