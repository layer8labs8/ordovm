#!/bin/sh
# Turns a bare Debian, Ubuntu or Fedora into a system for every day: systemd with its services, a user,
# tools and an SSH server. Runs once, inside of the VM, as root.
# Settings: ORDOVM_USER, ORDOVM_HOSTNAME, ORDOVM_TIMEZONE, ORDOVM_SSH_KEYS (one per line), and
# ORDOVM_DESKTOP=1 for a graphical desktop with the layouts ORDOVM_KEYBOARD (such as `az,us`).
# Says how far it is on descriptor 3, in the words of apt: `phase:<name>` and `…:…:<percent>:…`.
set -e
export DEBIAN_FRONTEND=noninteractive
user=${ORDOVM_USER:-user}
name=${ORDOVM_HOSTNAME:-ordovm}

# A server that does not answer for a moment is no reason to give up.
again() {
    for wait in 2 5 10; do
        "$@" && return
        sleep $wait
    done
    "$@"
}

# Lists that are only partly there are an error, too: packages would be missing later. And nobody
# needs a half finished system, so it does not have to reach the disk step by step.
with_apt() {
    echo "phase:lists" >&3
    again apt-get -q -o APT::Update::Error-Mode=any -o Acquire::Retries=3 -o APT::Status-Fd=3 update
    echo "phase:packages" >&3
    again apt-get -q -o Acquire::Retries=3 -o APT::Status-Fd=3 -o Dpkg::Options::=--force-unsafe-io \
        install -y --no-install-recommends "$@"
    apt-get clean
}

# The lines of dnf, `[ 3/40] …`, in the words of apt.
with_dnf() {
    set -o pipefail
    echo "phase:lists" >&3
    again dnf -y makecache
    echo "phase:packages" >&3
    again dnf_install "$@"
    dnf clean all
    set +o pipefail
}
dnf_install() {
    dnf -y --setopt=install_weak_deps=False install "$@" 2>&1 | tee -a /dev/stderr | awk '
        /^Running transaction/ { kind = "pmstatus" }
        match($0, /^\[ *[0-9]+\/[0-9]+\]/) {
            split(substr($0, 2, RLENGTH - 2), part, "/")
            printf "%s:dnf:%.1f:\n", kind ? kind : "dlstatus", 100 * part[1] / part[2]
            fflush()
        }' >&3
}

desktop=
if command -v dnf >/dev/null; then
    admins=wheel
    if [ "$ORDOVM_DESKTOP" = 1 ]; then
        desktop="xorg-x11-server-Xorg xorg-x11-drv-libinput xrandr xset setxkbmap xkeyboard-config dbus-x11 \
            lightdm lightdm-gtk xfce4-session xfce4-panel xfce4-settings xfwm4 xfdesktop Thunar \
            thunar-archive-plugin xfce4-terminal mousepad ristretto xfce4-notifyd at-spi2-core \
            greybird-light-theme greybird-xfwm4-theme elementary-xfce-icon-theme librsvg2 \
            epiphany dejavu-sans-fonts dejavu-sans-mono-fonts xdotool xclip \
            pipewire pipewire-pulseaudio pipewire-alsa wireplumber pulseaudio-utils gstreamer1-plugins-good"
    fi
    with_dnf $desktop systemd systemd-pam systemd-udev dbus-broker util-linux passwd sudo openssh-server openssh-clients \
        ca-certificates tzdata glibc-langpack-en hostname iproute iputils procps-ng findutils curl nano less git \
        bash-completion e2fsprogs
else
    admins=sudo
    if [ "$ORDOVM_DESKTOP" = 1 ]; then
        desktop="xserver-xorg-core xserver-xorg-input-libinput x11-xserver-utils xkb-data dbus-x11 dbus-user-session \
            lightdm lightdm-gtk-greeter xfce4 xfce4-terminal mousepad ristretto thunar-archive-plugin \
            xfce4-notifyd at-spi2-core greybird-gtk-theme elementary-xfce-icon-theme librsvg2-common \
            epiphany-browser fonts-dejavu-core xdotool xclip \
            pulseaudio gstreamer1.0-plugins-good gstreamer1.0-pulseaudio gstreamer1.0-libav gstreamer1.0-gl"
    fi
    with_apt $desktop systemd systemd-sysv libpam-systemd udev dbus dbus-user-session sudo openssh-server ca-certificates tzdata \
        iproute2 iputils-ping curl nano less git bash-completion e2fsprogs
    # These make a container small, and keep its services from starting.
    rm -f /usr/sbin/policy-rc.d /etc/apt/apt.conf.d/docker-* /etc/dpkg/dpkg.cfg.d/docker-*
fi

echo "phase:settings" >&3
echo "$name" > /etc/hostname
printf '127.0.0.1 localhost\n127.0.1.1 %s\n::1 localhost ip6-localhost ip6-loopback\n' "$name" > /etc/hosts
echo 'LANG=C.UTF-8' > /etc/default/locale
if [ -f "/usr/share/zoneinfo/$ORDOVM_TIMEZONE" ]; then
    ln -sf "/usr/share/zoneinfo/$ORDOVM_TIMEZONE" /etc/localtime
    echo "$ORDOVM_TIMEZONE" > /etc/timezone
fi
mkdir -p /mnt/host
echo '/dev/vda / ext4 defaults 0 1' > /etc/fstab

echo "phase:user" >&3
if ! id "$user" >/dev/null 2>&1; then
    # Without a password: the terminal logs in by itself, and SSH takes keys.
    useradd --create-home --shell /bin/bash --groups "$admins,adm" "$user"
fi
# With a terminal of its own in between, sudo prints lines that do not begin at the left edge here.
printf '%s ALL=(ALL) NOPASSWD:ALL\nDefaults !use_pty\n' "$user" > /etc/sudoers.d/ordovm
chmod 440 /etc/sudoers.d/ordovm
if [ -n "$ORDOVM_SSH_KEYS" ]; then
    home=$(getent passwd "$user" | cut -d: -f6)
    mkdir -p "$home/.ssh"
    echo "$ORDOVM_SSH_KEYS" > "$home/.ssh/authorized_keys"
    chmod 700 "$home/.ssh"
    chmod 600 "$home/.ssh/authorized_keys"
    chown -R "$user:" "$home/.ssh"
fi

echo "phase:services" >&3
units=/etc/systemd/system
cat > $units/ordovm-network.service <<END
[Unit]
Description=Network of the virtual machine
DefaultDependencies=no
After=systemd-remount-fs.service
Before=network-pre.target network.target network-online.target shutdown.target
Wants=network.target
Conflicts=shutdown.target
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/local/bin/ordovm-guestd --net-up
[Install]
WantedBy=sysinit.target
WantedBy=network-online.target
END
cat > $units/ordovm-guestd.service <<END
[Unit]
Description=Agent that answers the program outside of the virtual machine
DefaultDependencies=no
# The machine counts as ready when the agent answers: whoever waited for that may use SSH.
After=systemd-remount-fs.service ordovm-network.service ssh.socket sshd.socket
Before=shutdown.target
Conflicts=shutdown.target
[Service]
ExecStart=/usr/local/bin/ordovm-guestd
Restart=on-failure
# What it was asked to start goes on without it.
KillMode=process
Environment=HOME=/root LANG=C.UTF-8 PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
[Install]
WantedBy=multi-user.target
END
cat > $units/mnt-host.mount <<END
[Unit]
Description=Folder shared with the computer outside
# Not every virtual machine has one.
ConditionPathExistsGlob=/sys/bus/virtio/drivers/9pnet_virtio/virtio*
[Mount]
What=hostshare
Where=/mnt/host
Type=9p
Options=trans=virtio,version=9p2000.L
[Install]
WantedBy=local-fs.target
END
# On the kernel of WSL, systemd takes itself for a container and leaves the disk open.
mkdir -p /usr/lib/systemd/system-shutdown
printf '#!/bin/sh\nsync\nmount -o remount,ro /\n' > /usr/lib/systemd/system-shutdown/ordovm
chmod 755 /usr/lib/systemd/system-shutdown/ordovm
mkdir -p /etc/systemd/system.conf.d /etc/systemd/journald.conf.d
# The first is what a kernel of WSL gets, for the same reason.
for login in console-getty serial-getty@ttyS0; do
    mkdir -p $units/$login.service.d
    cat > $units/$login.service.d/ordovm.conf <<END
[Service]
ExecStart=
ExecStart=-/sbin/agetty --autologin $user --noclear --keep-baud 115200 - xterm-256color
# Older versions of systemd name the terminal instead of handing it over.
StandardInput=tty
StandardOutput=tty
END
done
# The window outside says how large it is, maybe before anybody is logged in.
cat > /etc/profile.d/ordovm-terminal.sh <<'END'
case $(tty) in /dev/console | /dev/ttyS0)
    [ -r /run/ordovm-terminal ] && stty $(cat /run/ordovm-terminal) 2>/dev/null ;;
esac
END
if [ "$ORDOVM_DESKTOP" = 1 ]; then
    # The screen is a plain picture in memory: drawing on it directly is the fastest, and nobody
    # is sitting in front of it who would want it to go dark.
    mkdir -p /etc/X11/xorg.conf.d /etc/lightdm/lightdm.conf.d /etc/xdg/xfce4/xfconf/xfce-perchannel-xml
    cat > /etc/X11/xorg.conf.d/10-ordovm.conf <<END
Section "Device"
    Identifier "OrdoVM"
    Driver "modesetting"
    Option "AccelMethod" "none"
EndSection
Section "ServerFlags"
    Option "BlankTime" "0"
    Option "StandbyTime" "0"
    Option "SuspendTime" "0"
    Option "OffTime" "0"
EndSection
END
    cat > /etc/default/keyboard <<END
XKBMODEL="pc105"
XKBLAYOUT="${ORDOVM_KEYBOARD:-us}"
XKBVARIANT=""
XKBOPTIONS="grp:alt_shift_toggle"
BACKSPACE="guess"
END
    if [ "$admins" = wheel ]; then
        # Fedora expects Firefox.
        sed -i "s/^WebBrowser=.*/WebBrowser=epiphany/" /etc/xdg/xfce4/helpers.rc
        browser=org.gnome.Epiphany.desktop
        printf "[Default Applications]\ntext/html=%s\nx-scheme-handler/http=%s\nx-scheme-handler/https=%s\n" \
            $browser $browser $browser > /etc/xdg/mimeapps.list
        # It does not read the file above.
        cat > /etc/X11/xorg.conf.d/00-keyboard.conf <<END
Section "InputClass"
    Identifier "keyboard"
    MatchIsKeyboard "on"
    Option "XkbLayout" "${ORDOVM_KEYBOARD:-us}"
    Option "XkbOptions" "grp:alt_shift_toggle"
EndSection
END
        systemctl enable lightdm.service
    fi
    # The user has no password to log in with again.
    groupadd -f nopasswdlogin
    gpasswd -a "$user" nopasswdlogin
    printf '[Seat:*]\nautologin-user=%s\nautologin-user-timeout=0\nuser-session=xfce\n' "$user" \
        > /etc/lightdm/lightdm.conf.d/50-ordovm.conf
    # Shadows and transparency are drawn by the processor here.
    cat > /etc/xdg/xfce4/xfconf/xfce-perchannel-xml/xfwm4.xml <<END
<?xml version="1.0" encoding="UTF-8"?>
<channel name="xfwm4" version="1.0">
  <property name="general" type="empty">
    <property name="theme" type="string" value="Greybird"/>
    <property name="use_compositing" type="bool" value="false"/>
  </property>
</channel>
END
    # The browser shuts its pages in with bubblewrap. On a kernel without user namespaces, that needs
    # the rights of root, which its newer versions refuse to take.
    if [ -e /proc/self/ns/user ]; then
        :
    elif command -v dpkg-statoverride >/dev/null; then
        dpkg-statoverride --update --add root root 4755 /usr/bin/bwrap 2>/dev/null || true
    else
        chmod 4755 /usr/bin/bwrap 2>/dev/null || true
    fi
    # It draws with the graphics card unless told otherwise.
    echo 'WEBKIT_DISABLE_DMABUF_RENDERER=1' >> /etc/environment
    # Runs a program in the session on the screen, for the agent.
    cat > /usr/local/bin/ordovm-desktop <<END
#!/bin/sh
id=\$(id -u $user)
cd "\$(getent passwd $user | cut -d: -f6)" || exit
exec runuser -u $user -- env DISPLAY=:0 XAUTHORITY="\$PWD/.Xauthority" HOME="\$PWD" \\
    XDG_RUNTIME_DIR=/run/user/\$id DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/\$id/bus "\$@"
END
    chmod 755 /usr/local/bin/ordovm-desktop
    systemctl set-default graphical.target
fi
printf '[Manager]\nDefaultTimeoutStopSec=5s\n' > /etc/systemd/system.conf.d/ordovm.conf
# A start looks through all of it: with 64 MB it took half as long again.
printf '[Journal]\nSystemMaxUse=16M\nRuntimeMaxUse=16M\n' > /etc/systemd/journald.conf.d/ordovm.conf
# systemd wants to offer a login there, but the agent talks to the outside through it.
systemctl mask serial-getty@hvc0.service
# The network has its name server from the agent; Ubuntu 22 has another one of its own.
systemctl mask systemd-resolved.service
rm -f /etc/resolv.conf
echo 'nameserver 10.0.2.3' > /etc/resolv.conf
# Whoever connects early waits for an answer, and nobody uses memory until then.
if [ "$admins" = wheel ]; then
    systemctl disable sshd.service
    systemctl enable sshd.socket
else
    systemctl disable ssh.service
    systemctl enable ssh.socket
fi
systemctl enable ordovm-network.service ordovm-guestd.service mnt-host.mount
systemctl disable apt-daily.timer apt-daily-upgrade.timer motd-news.timer e2scrub_all.timer e2scrub_reap.service dnf-makecache.timer \
    getty@tty1.service 2>/dev/null || true
chmod -x /etc/update-motd.d/10-help-text /etc/update-motd.d/60-unminimize 2>/dev/null || true
# Written by the start without systemd; the real one belongs to systemd.
rm -f /usr/local/sbin/poweroff
# From now on /init starts systemd.
touch /etc/ordovm-systemd
sync
echo "phase:ready" >&3
