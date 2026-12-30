# 8. Unix logins, and `sudo` for admins

**Decided:** each PC belongs to a Unix login of the server. Terminals, files and apps have its rights.
Whoever may use `sudo` there is an admin. Hotdesk has no list of users or rights of its own.

Before, terminals ran in a second container, and "admin" was a property of a PC. That was one more
system to learn, and the desktop was never the whole server.

- PCs still prove who they are with a key. The login says what they may do, and whoever sits at the
  PC doesn't type its password. So a PC is as much worth protecting as the login.
- The server runs as `root`, as a login screen does, and starts every shell and app as its login. It opens files
  in home folders in processes or threads that have the rights of that login.
- The page asks for a login that can use `sudo`, and its password. Linux checks it, so `passwd` changes it.
- The last login with `sudo` can't lose it on the page.
- There is one desktop. A window belongs to the login that opened it, and only that one and admins see
  its contents.
- In Docker, `root` is `root` to the kernel as well, but has fewer rights than Docker gives by default,
  and sees only the container.
- `/usr`, `/etc`, `/var`, `/opt` and `/home` are volumes, so the system survives a new container. Docker fills them
  once, and from then on `pacman -Syu` keeps them up to date.

**A shell of the PC itself** runs on that PC, in the program that also has the recovery tools. The
server knows that there is a window, but not what is typed or shown in it.
