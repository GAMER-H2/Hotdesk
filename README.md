<img src="assets/icon.svg" width="96" alt="Hotdesk icon">

# Hotdesk

One desktop for all your PCs. It lives on your home server: sit down at any PC and your
windows, files and apps are there. Programs and games still run on the PC in front of you,
with its own processor and graphics card.

> [!WARNING]
> **This project is completely AI coded.** Every line, including the tests and this
> README, was written by an AI (Claude). This is an **early prototype** that has run on
> virtual PCs and one real one. Nobody has audited its security, so keep it on your home
> network or VPN, never open it to the internet, and don't trust it with the only copy of
> anything.

![The desktop, with SuperTuxKart and a note](docs/screenshot.png)

## Install

This runs the server, and if you like a virtual Arch Linux PC to try it with, which you use from
your browser. You need Linux with Docker, 4 GB of free memory and 20 GB of disk space.

```
git clone https://github.com/GAMER-H2/hotdesk.git
cd hotdesk
./setup                         # makes a password and shows it
docker compose up -d --build    # compiles everything, in a few minutes
docker compose -f vm.yaml up -d --build    # the virtual PC, if you want one
```

| Page | What it is |
| --- | --- |
| `http://SERVER:7480` | The server: let PCs in, install and update apps |
| `http://SERVER:7481` | The virtual PC |
| `http://SERVER:7483` | The same in noVNC's own page, with buttons to shut it down, restart and reset it. The user is `hotdesk` |

All ask for the password, which `./setup` shows again at any time. For a second virtual PC on
port 7482, to see how the desktop is shared, use `docker compose -f vm.yaml --profile second up -d`.

In [Stevedore95](https://github.com/GAMER-H2/stevedore95), the server and the virtual PC are two
Docker apps with their pages. The virtual PC only runs when you start it, and stays off once it is
shut down. Without KVM (virtualisation, often off in the BIOS) it works, but slowly.

To uninstall, use `docker compose -f vm.yaml --profile second down` and `docker compose down`. Add
`-v` to delete the data too.

## Add a real PC

For a PC with CachyOS or Arch Linux, next to the desktop it has. Put `LISTEN=0.0.0.0` in the
server's `.env` and run `docker compose up -d` there once, then run this on the PC, with the
address of your server:

```
curl -fsSL https://raw.githubusercontent.com/GAMER-H2/hotdesk/main/install | sh -s 192.168.1.10
```

It installs one package and shows a code. Let the PC in on the server's page if the code there is
the same. Then log out, choose **Hotdesk** as the session on the login screen, and log in.
**Log out**, in the launcher, brings you back.

To update, run the same line again. To uninstall, put `remove` in place of the address.

Between sessions the PC only keeps the package, and its key and the server's address in
`~/.config/hotdesk`. While you are logged in, everything else is in memory. **Settings > Storage**
can put programs on the drive instead, which saves memory:

| Choice | Programs are |
| --- | --- |
| In memory only | gone after logging out. They have to fit in a quarter of the memory |
| On the drive until you log out | gone after logging out |
| Keep on the drive | there at the next login, so apps open faster |

A tenth of the drive, and at least 5 GB, always stays free. On a fuller drive nothing is kept. Your files and the data of your apps
are never on the drive. The programs there aren't encrypted.

## Admins

**Make admin**, on the server's page, trusts a PC with more. Whoever uses it can then:

- use `sudo` in the terminal, with the password of the page until you change it with `passwd`
- install, update and remove apps in **Settings > Apps**

Terminals run in a small Arch system of their own, with your home folder. What you install there
with `pacman` stays. Graphical programs can't show a window that way, so install those as apps.
Only admins see and use a terminal that an admin has opened. To start again with a fresh system,
run `docker compose down` and remove the volumes whose names start with `hotdesk_shell`.

## Use

| To | Do this |
| --- | --- |
| Open the launcher | Super, or the button at the bottom left |
| Install an app | On the server's page, or in **Settings > Apps** on an admin's PC, with its [Flathub](https://flathub.org) name such as `org.mozilla.firefox` |
| See the desktop of another PC | Click its name at the bottom right, or Super + ← → |
| Add or rename a space | **+**, or double-click its name |
| Close a space, or a window | Right-click it in the taskbar |
| Continue an app on this PC | **Move here** in its window. It closes there, and opens here with your data |
| Switch or close windows | Alt + Tab, Alt + F4 |
| Set up the screen, the sound or the storage | **Settings** in the launcher |
| Open a shell of the PC itself | **Open a shell of this PC**, at the top of a terminal |
| Change the volume | The volume keys, or the button at the bottom right |
| Log out (real PCs) | Launcher, then **Log out** |

- **Hotdesk's own apps** (Files, Notes, Terminal) run on the server. Several PCs can use the
  same window at once. A shell of a PC is the exception: it is only seen on that PC.
- **Linux apps** run on one PC at a time. The others show where, with a button to move them.
- **Settings** are kept on the server for each PC. A new resolution goes back after 15 seconds
  unless you keep it, in case the screen stays black.
- **Files** in your home folder are on the server, for all apps and PCs.

The server also has commands, see `docker compose exec server hotdesk-server --help`.

## If the server is gone

After 3 seconds without an answer the desktop freezes and says why: no network, VPN down, wrong
address, or the service has stopped. Apps are paused, and go on when the server is back.
Until then the PC offers tools of its own: network settings, the server's address, waking the
server up, logs, a shell, logging out and power.

## How it works

| Project | What it does |
| --- | --- |
| **Hotdesk** | The server, and the program on each PC that runs apps |
| **[DMFL](https://github.com/GAMER-H2/dmfl)** | The language for the interfaces of Hotdesk's own apps |
| **[LIFT](https://github.com/GAMER-H2/lift)** | The protocol between the server and the PCs |
| **[Porthole](https://github.com/GAMER-H2/porthole)** | Draws the screen of each PC |

- A PC keeps no data that matters. Programs are kept in a cache, and an app can start before all
  of its files have arrived.
- An update only sends the parts of a program that changed. The previous version stays, to go
  back to.
- The data of a running app is saved on the server every 10 seconds, and older versions are kept.
- The reasons behind the design are in [docs/decisions](docs/decisions).

## Good to know

- **Measured** with two simulated PCs on one machine: a letter typed on one shows on the other
  after 6 ms, and dragging a window feels the same with 50 ms to the server as with none.
- **Tried** on a real PC with CachyOS: YouTube in 4K at 60 frames, and SuperTuxKart in 1440p at
  165, with no difference anyone could feel. Steam and other games haven't been tried.
- **Missing:** Steam and Proton, a desktop across several screens, Bluetooth, screen sharing,
  starting PCs over the network, and encryption of programs on a PC's drive.
- Large games only fit with programs on the drive, and none has been tried yet.
- A PC that isn't an admin can still change files in the home folder, and with them what a terminal
  runs when it opens. So only let PCs in that you trust.
- If Hotdesk fails on a real PC, you are back at the login screen, and `/tmp/hotdesk-1000.log`
  says why until the PC is turned off. Ctrl + Alt + F3 always gets you a text console.
- Sound only works on real PCs, not on the virtual one in the browser. An app that may play
  sound can also listen to the microphone.
- Apps can't open links or files in other apps yet, or use the file dialogs of the system.
- An app that crashes, or a PC that loses power, can lose the last 10 seconds.
- A note that was never saved is lost when the server restarts.
- Files larger than 60 MB can't be saved to the home folder from an app.
- Joining Wi-Fi or a VPN, waking the server and the power buttons are untested.
- The two pages use plain HTTP. PCs talk to the server encrypted, and have to be let in first.

## Develop

Compiling needs Rust, clang, CMake and the libraries named in the
[Dockerfile](deploy/Dockerfile). `cargo test` also needs `porthole` and `ui-host` in the path,
and bubblewrap and FUSE: its tests run a server and several PCs without screens, over a
network that they slow down and cut.

## Licence

Copyright (C) 2026 GAMER-H2. Hotdesk is free software under the
[GNU General Public License, version 3](LICENSE).
