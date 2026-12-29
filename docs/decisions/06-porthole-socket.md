# 6. A private socket next to Wayland

**Decided:** the session and native apps talk to Porthole over a private Unix socket, with
pixels in shared memory. Only ordinary Linux apps use Wayland.

Native apps hand over several finished layers with positions, scroll areas and movements, so
Porthole can animate them alone. Wayland has nothing for that, and an extension would be
visible to every app. Apps never see the private socket:
their sandbox only contains the Wayland one.
