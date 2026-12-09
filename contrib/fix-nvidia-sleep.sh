#!/bin/sh
# Make CUDA, and so NVENC, survive suspend with the NVIDIA proprietary driver.
# Run as root:  sudo sh contrib/fix-nvidia-sleep.sh
#
# The nvidia packages install sleep hooks (elogind: /usr/libexec/elogind/system-sleep/
# nvidia.sh, zzz: /etc/zzz.d) that call nvidia-sleep.sh, but the driver only saves the
# GPU's memory across sleep with NVreg_PreserveVideoMemoryAllocations=1, which is off by
# default. Without it, CUDA fails with CUDA_ERROR_UNKNOWN after waking up.
#
# 1. Reloads nvidia_uvm now (fixes CUDA until the next sleep).
# 2. Turns the option on (video memory is saved to /var/tmp during sleep); it takes
#    effect after a reboot.
set -eu
[ "$(id -u)" = 0 ] || { echo "run with sudo"; exit 1; }

echo "== 1. reloading nvidia_uvm"
if [ "$(cat /sys/module/nvidia_uvm/refcnt 2>/dev/null || echo 0)" != 0 ]; then
    echo "   nvidia_uvm is in use (a CUDA program is running); close it and run this"
    echo "   again, or just reboot after this script"
else
    modprobe -r nvidia_uvm 2>/dev/null || true
    modprobe nvidia_uvm
    echo "   done"
fi

echo "== 2. /etc/modprobe.d/nvidia-sleep.conf"
printf '%s\n' \
    '# Keep video memory (and CUDA/NVENC) working across suspend; see nvidia-sleep.sh.' \
    'options nvidia NVreg_PreserveVideoMemoryAllocations=1 NVreg_TemporaryFilePath=/var/tmp' \
    > /etc/modprobe.d/nvidia-sleep.conf
echo "   done"
kver=$(uname -r)
img=/boot/initramfs-$kver.img
if [ -f "$img" ] && lsinitrd "$img" 2>/dev/null | grep -q '/nvidia\.ko'; then
    echo "   the NVIDIA driver loads from the initramfs: rebuilding it to include the option"
    dracut --force "$img" "$kver"
    echo "   done"
fi

echo
echo "Done. GPU encoding works again now; the sleep fix is active after the next reboot."
