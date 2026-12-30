# The server, its terminals, the package for real PCs, and a virtual PC.
#
# Targets: server, shell, package, pc. With BINARIES set to an image that has them in /out, nothing is compiled.
ARG BINARIES=build

FROM archlinux:base-devel AS build
RUN pacman -Syu --noconfirm --needed rust git cmake clang wayland libxkbcommon pixman libinput seatd mesa libdrm systemd-libs fuse3 fontconfig \
 && pacman -Scc --noconfirm
ENV CARGO_TARGET_DIR=/target CARGO_PROFILE_RELEASE_DEBUG=0
# Exact versions, so an update of them is never missed because of Docker's cache.
ARG PORTHOLE=34d0f4fbe9358747a066351aae11ac668661d6ab
ARG DMFL=d1a2f1c311ef36f6c6eb268b0334c5507760f7c9
RUN cargo install --locked --root /out --git https://github.com/GAMER-H2/porthole --rev $PORTHOLE porthole
RUN cargo install --locked --root /out --git https://github.com/GAMER-H2/dmfl --rev $DMFL dmfl-ui-host
COPY Cargo.toml Cargo.lock /src/
COPY crates /src/crates
COPY apps /src/apps
RUN cd /src && cargo build --locked --release -p hotdesk-server -p hotdesk-client -p hotdesk-recovery \
 && cp /target/release/hotdesk-server /target/release/hotdesk-client /target/release/hotdesk-recovery /out/bin/
# Static, because admins may change every library where it runs.
RUN cd /src && RUSTFLAGS="-C target-feature=+crt-static" cargo build --locked --release --target x86_64-unknown-linux-gnu -p hotdesk-shell \
 && cp /target/x86_64-unknown-linux-gnu/release/hotdesk-shell /out/bin/

FROM ${BINARIES} AS binaries

# ---- The server ----
FROM archlinux:base AS server
RUN pacman -Syu --noconfirm --needed flatpak ostree ca-certificates && pacman -Scc --noconfirm
COPY --from=binaries /out/bin/hotdesk-server /usr/bin/
RUN useradd -u 1000 -d /data/home -M hotdesk && install -d -o 1000 -g 1000 /data /data/home
USER 1000:1000
ENV HOTDESK_DATA=/data HOTDESK_WEB=0.0.0.0:8080 HOME=/tmp
VOLUME /data
CMD ["hotdesk-server", "run"]

# ---- Where the terminals of the server are: a small Arch system that admins can change ----
FROM archlinux:base AS shell
RUN pacman -Syu --noconfirm --needed sudo less nano && pacman -Scc --noconfirm
# The socket in /run/hotdesk-shell is for the server, which is in group 7480. The user here isn't.
RUN useradd -u 1000 -M -d /home/hotdesk -s /bin/bash hotdesk && install -d -o 1000 -g 1000 /home/hotdesk && install -d /run/hotdesk-shell \
 && echo "hotdesk ALL=(ALL:ALL) ALL" > /etc/sudoers.d/hotdesk && chmod 440 /etc/sudoers.d/hotdesk && passwd -l root
COPY --from=binaries /out/bin/hotdesk-shell /hotdesk-shell
CMD ["/hotdesk-shell"]

# ---- For real PCs: docker build --target package -o . -f deploy/Dockerfile . ----
FROM archlinux:base-devel AS pack
COPY deploy/session /pack
COPY --from=binaries /out/bin /pack/bin
RUN rm -f /pack/bin/hotdesk-s* && chown -R nobody /pack && cd /pack && runuser -u nobody -- env PKGDEST=/pack makepkg --nodeps && mkdir /out && cp *.pkg.tar.zst /out/hotdesk-client-x86_64.pkg.tar.zst

FROM scratch AS package
COPY --from=pack /out /

# ---- What the PC starts from ----
FROM archlinux:base AS guest
COPY deploy/guest/mkinitcpio.conf /etc/mkinitcpio.conf.d/hotdesk.conf
COPY deploy/guest/volatile /etc/initcpio/install/volatile
RUN pacman -Syu --noconfirm --needed linux mkinitcpio erofs-utils e2fsprogs networkmanager iputils mesa vulkan-intel vulkan-radeon seatd libinput \
      libxkbcommon pixman fuse3 bubblewrap xorg-xwayland xwayland-satellite inter-font noto-fonts noto-fonts-emoji ttf-jetbrains-mono adwaita-cursors \
 && pacman -Scc --noconfirm
COPY --from=binaries /out/bin/porthole /out/bin/ui-host /out/bin/hotdesk-client /out/bin/hotdesk-recovery /usr/bin/
COPY deploy/guest/units /etc/systemd/system
COPY deploy/guest/fstab /etc/fstab
RUN ln -s /dev/null /etc/tmpfiles.d/systemd-resolve.conf && useradd -u 1000 -G seat,video,render,input hotdesk && passwd -l root \
 && systemctl enable NetworkManager seatd porthole hotdesk-client hotdesk-recovery shell@hvc0 \
 && systemctl disable getty@tty1 && systemctl mask serial-getty@ttyS0 systemd-firstboot systemd-homed systemd-networkd systemd-resolved systemd-timesyncd NetworkManager-wait-online \
 && install -d /var/lib/hotdesk-client /boot/pc && rm -f /etc/machine-id && touch /etc/machine-id \
 && mkinitcpio -k "$(ls /usr/lib/modules)" -g /boot/pc/initrd && cp /usr/lib/modules/*/vmlinuz /boot/pc/vmlinuz \
 && cd /usr/lib/modules/*/kernel/drivers && rm -rf media infiniband iio staging net/wireless net/ethernet gpu/drm/amd gpu/drm/nouveau gpu/drm/i915 gpu/drm/xe gpu/drm/radeon scsi \
 && depmod "$(ls /usr/lib/modules)" \
 && rm -rf /boot/*.img /boot/vmlinuz-linux /usr/lib/modules/*/vmlinuz /usr/lib/*.a /usr/include /usr/share/{doc,man,info,gtk-doc,gir-1.0,i18n,locale}

FROM guest AS disk
# Its root is read-only. What changes while it runs is kept in memory, and lost when it is turned off.
RUN --mount=type=bind,from=guest,target=/pc mkdir /out && cp /pc/boot/pc/* /out/ && mkfs.erofs -d1 -zlz4hc -C65536 --exclude-path=boot --exclude-path=etc/resolv.conf --exclude-path=proc/self /out/root.erofs /pc

# ---- The virtual PC ----
FROM alpine:3.23 AS pc
RUN apk add --no-cache qemu-system-x86_64 qemu-img qemu-hw-display-virtio-gpu qemu-hw-display-virtio-gpu-pci qemu-hw-display-virtio-gpu-gl qemu-hw-display-virtio-gpu-pci-gl \
      qemu-ui-egl-headless qemu-ui-opengl mesa-dri-gallium mesa-egl mesa-gbm mesa-gles mesa-gl nginx novnc socat
COPY deploy/pc/nginx.conf /etc/nginx/nginx.conf
COPY deploy/pc/index.html /usr/share/novnc/index.html
COPY deploy/pc/start deploy/pc/shell /usr/local/bin/
COPY --from=disk /out /pc
VOLUME /data
CMD ["start"]
