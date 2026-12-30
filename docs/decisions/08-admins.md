# 8. Shells in a container of their own, and admins

**Decided:** terminals run in a second container, with the home folder but nothing else of the
server. An admin's shell can use `sudo`, and any other can't gain rights at all.

Before, they ran next to the server and as its user. Every PC could read the server's key and the
password of its page, and write itself into the list of PCs. With that, "admin" would have meant
nothing.

- The server asks for a shell over a socket that only it can open, and says whether it is for an
  admin. For others, the kernel's `no_new_privs` makes `sudo` useless.
- The container has fewer rights than Docker gives by default, but `root` in it is still `root`
  to the kernel. Make only those PCs admins that may do everything on the server.
- `/usr`, `/etc`, `/var` and `/opt` are volumes, so packages survive a new container. Docker fills
  them once, and from then on `pacman -Syu` keeps them up to date.
- Windows are shared, so a terminal of an admin shows others only that it is one.
- Admin is a property of the PC, not of a person: PCs have keys, and Hotdesk knows no users.

**A shell of the PC itself** runs on that PC, in the program that also has the recovery tools. The
server knows that there is a window, but not what is typed or shown in it.

**Open:** all terminals share one user and one home folder. A PC that isn't an admin can still put
something in `.bashrc` that waits for an admin, or listen to the terminal of one.
