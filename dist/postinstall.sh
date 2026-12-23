#!/bin/sh
# Postinstall script of the .deb and .rpm packages (dist/nfpm.yaml): creates
# the group rxh of the admin socket, which rxh.service runs with, and gives it
# the configuration. dist/rxh-bin.install does the same for pacman.
set -e
if command -v systemd-sysusers >/dev/null 2>&1; then
    systemd-sysusers /usr/lib/sysusers.d/rxh.conf
elif ! getent group rxh >/dev/null 2>&1; then
    groupadd --system rxh
fi

# The configuration can hold tokens: only root and the group rxh read it.
# The files are unpacked before the group exists, as root:root, and earlier
# versions installed it as 0644. Any other mode or owner was set on purpose.
config=/etc/rxh/rxh.toml
case $(stat -c '%a %U:%G' "$config" 2>/dev/null) in
'644 root:root' | '640 root:root')
    chgrp rxh "$config"
    chmod 0640 "$config"
    ;;
esac
