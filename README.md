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
your browser. You need Linux with Docker, 4 GB of free memory and 25 GB of disk space.

```
git clone https://github.com/GAMER-H2/hotdesk.git
cd hotdesk
./setup                         # makes your login and its password, and shows them
docker compose up -d --build    # compiles everything, in a few minutes
docker compose -f vm.yaml up -d --build    # the virtual PC, if you want one
```

| Page | What it is |
| --- | --- |
| `http://SERVER:7480` | The server: let PCs in, and manage logins |
| `http://SERVER:7481` | The virtual PC |
| `http://SERVER:7483` | The same in noVNC's own page, with buttons to shut it down, restart and reset it. The user is `hotdesk` |

All ask for the password, which `./setup` shows again at any time. If you change it with `passwd`,
only the first page follows. For a second virtual PC on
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

It installs one package and shows a code. If the code on the server's page is the same, choose the
login the PC belongs to and let it in. Then log out, choose **Hotdesk** as the session on the login screen, and log in.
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

With the last two, games in your home folder count as programs: those of Steam, Prism Launcher and
Bottles, and all in `~/Games`. The PC keeps what it has read of their larger files, and fetches the rest of
a file while a game has it open. It also keeps the shaders made for its graphics card. The rest of
your home folder stays on the server.

A tenth of the drive, and at least 5 GB, always stays free. On a fuller drive nothing is kept.
Nothing on it is encrypted.

## The server is your system

The desktop is an ordinary Arch Linux system, and the terminal is a shell on it. In Docker, that
system is the container. It can't change the computer that Docker runs on.

- **Logins** are Unix users, each with a home folder. Each PC belongs to one, which you choose on
  the server's page. Add more there, or with `useradd`.
- **Admins** are the logins that can use `sudo`, so those in the group `wheel`. Only they can sign in
  on the page.
- **Apps** come from wherever you like. What has an entry in the app menu there is in the launcher
  a moment later:

```
sudo pacman -Syu gimp     # from Arch
paru visual studio code   # look for it in the AUR too, and choose
```

Firefox and SuperTuxKart are there from the start. Everything you install or change stays when the
container is rebuilt. That also means a rebuild doesn't update it, so run `paru` now and then, which
updates everything.

There is one desktop, which everyone shares. A window works with the rights of the login that opened
it: others see that it is there, but only that login and those with `sudo` can use it.

### Steam

```
sudo pacman -Syu steam lib32-vulkan-radeon lib32-vulkan-intel
```

Set **Settings > Storage** to **Keep on the drive** on each PC you play on, and log in again. Steam's first
start takes some minutes, the first of them without a window. Games are installed once, on the server, and
Steam has to stay open on a PC while it downloads them. Closing its window doesn't end it.

## Use

| To | Do this |
| --- | --- |
| Open the launcher | Super, or the button at the bottom left |
| Install an app | `paru NAME` in a terminal |
| Run a graphical program from a terminal | `hotdesk run NAME` |
| See the desktop of another PC | Click its name at the bottom right, or Super + ← → |
| Add or rename a space | **+**, or double-click its name |
| Close a space, or a window | Right-click it in the taskbar |
| Continue an app on this PC | Open it, and choose **Move here**. It closes there, and opens here with your data |
| Switch or close windows | Alt + Tab, Alt + F4 |
| Set up the screen, the sound or the storage | **Settings** in the launcher |
| Open a shell of the PC itself | **Open a shell of this PC**, at the top of a terminal |
| Full screen, and back | Super + F. Games do it themselves |
| See how busy everything is (admins) | **Performance** in the launcher. Again closes it |
| Change the volume | The volume keys, or the button at the bottom right |
| Log out (real PCs) | Launcher, then **Log out** |

- **Hotdesk's own apps** (Files, Notes, Terminal) run on the server. Several PCs can use the
  same window at once. A shell of a PC is the exception: it is only seen on that PC.
- **Linux apps** run on the PC in front of you, with the programs and the home folder of the server.
  The other PCs show where they are.
- **A space** is as large as the screen that shows it, or the largest of several, and its windows
  come along.
- **Settings** are kept on the server for each PC. A new resolution goes back after 15 seconds
  unless you keep it, in case the screen stays black.

### Performance

It stays above everything, also above games, and you can drag it by its top. It shows the processor, memory,
graphics card, drive and network of the server and the PC in front of you, the frames of the app in front,
and what is being sent. As long as it is open, each second becomes a line in a CSV file in `~/Performance` on the
server, with more figures than there is room for on the screen. Nothing else is recorded.

In Docker, the network of the server is that of its container. How much a figure says depends on the driver:
for Intel graphics cards it is the time they were awake, without memory, and for NVIDIA there is none.

The server also has commands, see `hotdesk help` in a terminal, or
`docker compose exec server hotdesk help`.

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

- A PC fetches the parts of a program as it needs them, and an app starts before all of them have
  arrived. When you update a package, PCs only fetch what changed.
- The home folder is never copied. Apps on a PC read and write it on the server, so everything sees
  the same files at once. Files of games that nobody changed for 40 seconds are the exception: a PC asks about them
  every 10 seconds, so a change by another PC can take that long to show.
- The reasons behind the design are in [docs/decisions](docs/decisions).

## Good to know

- **Measured** with two simulated PCs on one machine: a letter typed on one shows on the other
  after 6 ms, and dragging a window feels the same with 50 ms to the server as with none.
- **Files of a game**, over a simulated Wi-Fi of 500 Mbit/s that loses 1 packet in 500: 60 MB/s for large ones, and 1 ms for
  each small one. Before 0.7 it was 9 MB/s and 14 ms.
- **Tried** on a real PC with CachyOS: YouTube in 4K at 60 frames, and SuperTuxKart in 1440p at
  165, with no difference anyone could feel.
- **Cyberpunk 2077** runs with Steam and Proton on the same PC, about as fast as it should. Its first start took ten
  minutes.
- **Only x86-64 PCs with AMD or Intel graphics.** For NVIDIA there is no driver yet.
- **Missing:** a desktop across several screens, Bluetooth, screen sharing,
  starting PCs over the network, and encryption of programs on a PC's drive.
- If the screen flickers or gets brighter in games, set **Settings > Display > Variable refresh rate** to **Never**.
- Wi-Fi is the limit for most PCs. **Performance** shows what it is set to, of which about half gets through. A cable
  brings up to 110 MB/s.
- Large games only fit with programs on the drive.
- Logins protect files from each other on the server, but `sudo` can do anything there, and a PC can do
  whatever its login can. So only let PCs in that you trust.
- Apps on a PC see the programs, the settings in `/etc` and your home folder. They don't see the rest
  of the server, such as `/var` or `/srv`.
- In Docker the system has no systemd, so services of packages don't start.
- Apps keep `~/.cache` on each PC, in memory until you log out, not on the server.
- If Hotdesk fails on a real PC, you are back at the login screen, and `/tmp/hotdesk-1000.log`
  says why until the PC is turned off. Ctrl + Alt + F3 always gets you a text console.
- Sound only works on real PCs, not on the virtual one in the browser. An app that may play
  sound can also listen to the microphone.
- Apps can't open links or files in other apps yet, or use the file dialogs of the system.
- If a PC loses power, its apps can lose what they wrote in the last moment. If you take over an app
  from a PC that is gone, what wasn't saved there is lost.
- Two programs that lock the same file only notice each other on the same PC.
- A note that was never saved is lost when the server restarts.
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
