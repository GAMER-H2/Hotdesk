# The server, the package for real PCs, and a virtual PC.
#
# Targets: server, package, pc. With BINARIES set to an image that has them in /out, nothing is compiled.
ARG BINARIES=build

FROM archlinux:base-devel AS build
RUN pacman -Syu --noconfirm --needed rust git cmake clang wayland libxkbcommon pixman libinput seatd mesa libdrm systemd-libs fuse3 fontconfig \
 && rm -rf /var/cache/pacman/pkg/*
ENV CARGO_TARGET_DIR=/target CARGO_PROFILE_RELEASE_DEBUG=0
# Exact versions, so an update of them is never missed because of Docker's cache.
ARG PORTHOLE=876592f736e6c393c4e024fa4c3a477d5fb4a240
ARG DMFL=b9749200e8357d43abbce198881ac2d06e8de5cd
RUN cargo install --locked --root /out --git https://github.com/GAMER-H2/porthole --rev $PORTHOLE porthole
RUN cargo install --locked --root /out --git https://github.com/GAMER-H2/dmfl --rev $DMFL dmfl-ui-host
COPY Cargo.toml Cargo.lock /src/
COPY crates /src/crates
COPY apps /src/apps
RUN cd /src && cargo build --locked --release -p hotdesk-client -p hotdesk-recovery \
 && cp /target/release/hotdesk-client /target/release/hotdesk-recovery /out/bin/
# Static, because every library may change where it runs.
RUN cd /src && RUSTFLAGS="-C target-feature=+crt-static" cargo build --locked --release --target x86_64-unknown-linux-gnu -p hotdesk-server \
 && cp /target/x86_64-unknown-linux-gnu/release/hotdesk-server /out/bin/

FROM ${BINARIES} AS binaries

# ---- paru, for programs from the AUR. It is a package like any other there, and updates itself ----
FROM archlinux:base-devel AS paru
RUN pacman -Syu --noconfirm --needed git rust && rm -rf /var/cache/pacman/pkg/* && useradd -m build && mkdir /out
RUN su build -c 'cd && git clone -q --depth 1 https://aur.archlinux.org/paru.git && cd paru && makepkg' \
 && rm -f /home/build/paru/paru-debug-* && cp /home/build/paru/paru-*.pkg.tar.zst /out/

# ---- The server: an ordinary Arch system, with the apps for all PCs ----
FROM archlinux:base-devel AS server
# The image leaves out manuals and translations, which people may want here.
# Steam needs 32-bit libraries, and its games look for this language.
RUN sed -i '/^NoExtract/d' /etc/pacman.conf && printf '\n[multilib]\nInclude = /etc/pacman.d/mirrorlist\n' >> /etc/pacman.conf \
 && echo 'en_US.UTF-8 UTF-8' >> /etc/locale.gen \
 && pacman -Syu --noconfirm glibc sudo git less nano man-db bash-completion dbus xdg-utils firefox supertuxkart \
      mesa vulkan-radeon vulkan-intel libpulse pulseaudio-alsa noto-fonts noto-fonts-emoji adwaita-cursors \
 && locale-gen && rm -rf /var/cache/pacman/pkg/*
COPY --from=paru /out /tmp/paru
# With the best results last, where they are next to the question.
RUN pacman -U --noconfirm /tmp/paru/*.pkg.tar.zst && rm -r /tmp/paru && sed -i 's/^#BottomUp$/BottomUp/' /etc/paru.conf && grep -qx BottomUp /etc/paru.conf
COPY deploy/server /etc
RUN chmod 750 /etc/sudoers.d && chmod 440 /etc/sudoers.d/wheel && passwd -l root \
 && chmod 755 /etc/skel/.config && chmod 644 /etc/skel/.config/* && cd /etc/skel && mkdir Desktop Documents Downloads Music Pictures Videos
# Outside of what the volumes hold, so a new version always counts.
COPY --from=binaries /out/bin/hotdesk-server /hotdesk-server
ENV HOTDESK_DATA=/data HOTDESK_WEB=0.0.0.0:8080
CMD ["/hotdesk-server", "serve"]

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
 && rm -rf /var/cache/pacman/pkg/*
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
