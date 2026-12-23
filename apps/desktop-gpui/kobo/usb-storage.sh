#!/bin/sh
# Share the onboard partition with a USB host after Bokheim has exited, then
# start Bokheim again. run.sh copies this script and FBInk to /tmp, because
# nothing may keep /mnt/onboard open while the computer owns it.
# Module handling follows KOReader's KoboUSBMS (start-usbms.sh, end-usbms.sh).
set -u
WORKDIR=$1
HERE=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ONBOARD=/mnt/onboard
export PATH=/sbin:/bin:/usr/sbin:/usr/bin
unset LD_LIBRARY_PATH LD_PRELOAD
cd /

show() {
    "$HERE/fbink" -q -c -f -p -m -M -W GC16 -S 3 "$1" || true
}

relaunch() {
    if ! grep -q " $ONBOARD " /proc/mounts; then
        show 'Could not reopen the storage. Restarting the Kobo...'
        sleep 5
        /sbin/reboot
        exit 1
    fi
    cat "$HERE/log" >>"$WORKDIR/desktop-gpui-kobo.log" 2>/dev/null
    rm -rf "$HERE"
    exec /bin/sh "$WORKDIR/run.sh" </dev/null >/dev/null 2>&1
}

# Same rule as kobo_device::battery::external_power.
cable_connected() {
    reported=0
    for supply in /sys/class/power_supply/*; do
        case "${supply##*/}" in bd71827_bat|mc13892_bat|battery) continue ;; esac
        [ "$(cat "$supply/type" 2>/dev/null)" = Battery ] && continue
        online=$(cat "$supply/online" 2>/dev/null) || continue
        # Any non-zero value is online; the Libra 2 reports 4.
        [ -n "$online" ] && [ "$online" != 0 ] && return 0
        reported=1
    done
    [ "$reported" -eq 0 ] || return 1
    for battery in bd71827_bat mc13892_bat battery; do
        status=$(cat "/sys/class/power_supply/$battery/status" 2>/dev/null) || continue
        case "$status" in Charging|Full|Not\ charging) return 0 ;; *) return 1 ;; esac
    done
    return 1
}

# Some firmware builds have these modules built in.
load_module() {
    grep -q "^$(basename "$1" .ko) " /proc/modules || insmod "$1" || printf 'Could not load %s; continuing\n' "$1"
}

unload_module() {
    if grep -q "^$1 " /proc/modules; then
        rmmod "$1"
    fi
}

if [ -z "${PLATFORM:-}" ] && [ "$(ls /drivers 2>/dev/null | wc -l)" -eq 1 ]; then
    PLATFORM=$(ls /drivers)
fi
MODULES="/drivers/${PLATFORM:-unknown}"
GADGETS="$MODULES/usb/gadget"
PARTITION=''
while read -r mount_source mount_target _; do
    if [ "$mount_target" = "$ONBOARD" ]; then
        PARTITION=$mount_source
        break
    fi
done </proc/mounts
CONFIGFS_GADGET=''
CONFIGFS_CREATED=0
PREVIOUS_UDC=''

start_export() {
    if [ "${PLATFORM:-}" = mt8113t-ntx ]; then
        # MediaTek devices use a configfs gadget, which the firmware may already have.
        if [ -e /etc/init.d/usb-gadget ]; then
            CONFIGFS_GADGET=/sys/kernel/config/usb_gadget/kobo
        else
            CONFIGFS_GADGET=/sys/kernel/config/usb_gadget/g1
        fi
        if [ ! -d "$CONFIGFS_GADGET" ]; then
            mkdir -p "$CONFIGFS_GADGET" || return 1
            CONFIGFS_CREATED=1
            echo 0x1d6b >"$CONFIGFS_GADGET/idVendor"
            echo 0x0104 >"$CONFIGFS_GADGET/idProduct"
        fi
        PREVIOUS_UDC=$(cat "$CONFIGFS_GADGET/UDC" 2>/dev/null)
        [ -z "$PREVIOUS_UDC" ] || echo '' >"$CONFIGFS_GADGET/UDC"
        mkdir -p "$CONFIGFS_GADGET/strings/0x409" "$CONFIGFS_GADGET/configs/c.1/strings/0x409" "$CONFIGFS_GADGET/functions/mass_storage.0" || return 1
        echo "$PARTITION" >"$CONFIGFS_GADGET/functions/mass_storage.0/lun.0/file" || return 1
        echo 1 >"$CONFIGFS_GADGET/functions/mass_storage.0/lun.0/removable"
        [ -L "$CONFIGFS_GADGET/configs/c.1/mass_storage.0" ] || ln -s "$CONFIGFS_GADGET/functions/mass_storage.0" "$CONFIGFS_GADGET/configs/c.1/" || return 1
        udc=$(ls /sys/class/udc | head -n 1)
        [ -n "$udc" ] && echo "$udc" >"$CONFIGFS_GADGET/UDC"
    elif [ -e "$MODULES/g_mass_storage.ko" ]; then
        insmod "$MODULES/g_mass_storage.ko" file="$PARTITION" stall=0 removable=1
    else
        case "${PLATFORM:-}" in
            mx6sll-ntx|mx6ull-ntx)
                load_module "$GADGETS/configfs.ko"
                load_module "$GADGETS/libcomposite.ko"
                load_module "$GADGETS/usb_f_mass_storage.ko"
                ;;
            mx6sl-ntx) ;;
            *)
                load_module "$GADGETS/arcotg_udc.ko"
                sleep 2
                ;;
        esac
        insmod "$GADGETS/g_file_storage.ko" file="$PARTITION" stall=0 removable=1
    fi
}

stop_export() {
    if [ -n "$CONFIGFS_GADGET" ]; then
        echo '' >"$CONFIGFS_GADGET/UDC" 2>/dev/null
        rm -f "$CONFIGFS_GADGET/configs/c.1/mass_storage.0"
        rmdir "$CONFIGFS_GADGET/functions/mass_storage.0" 2>/dev/null
        if [ "$CONFIGFS_CREATED" -eq 1 ]; then
            rmdir "$CONFIGFS_GADGET/configs/c.1/strings/0x409" "$CONFIGFS_GADGET/configs/c.1" "$CONFIGFS_GADGET/strings/0x409" "$CONFIGFS_GADGET" 2>/dev/null
        elif [ -n "$PREVIOUS_UDC" ]; then
            echo "$PREVIOUS_UDC" >"$CONFIGFS_GADGET/UDC"
        fi
    else
        unload_module g_mass_storage
        unload_module g_file_storage
        case "${PLATFORM:-}" in
            mx6sll-ntx|mx6ull-ntx)
                unload_module usb_f_mass_storage
                unload_module libcomposite
                unload_module configfs
                ;;
            mx6sl-ntx) ;;
            *) unload_module arcotg_udc ;;
        esac
    fi
    sleep 1
}

printf '[%s] USB storage: platform=%s partition=%s\n' "$(date)" "${PLATFORM:-}" "$PARTITION"
case "$PARTITION" in
    /dev/*) ;;
    *)
        show 'The storage cannot be shared on this Kobo.'
        sleep 3
        relaunch
        ;;
esac
show 'Connecting to computer...'
# Helpers Bokheim started, such as a pending bluetoothctl, can outlive it with
# their working directory on the partition. Bokheim has exited, so stop them.
for proc in /proc/[0-9]*; do
    case "$(readlink "$proc/cwd" 2>/dev/null)" in "$ONBOARD" | "$ONBOARD"/*) ;; *) continue ;; esac
    printf 'Stopping leftover process %s (%s)\n' "${proc#/proc/}" "$(cat "$proc/comm" 2>/dev/null)"
    kill "${proc#/proc/}" 2>/dev/null
done
sleep 1
sync
echo 3 >/proc/sys/vm/drop_caches
if ! umount "$ONBOARD"; then
    printf 'Onboard storage is busy:\n'
    fuser -m "$ONBOARD" 2>&1 || true
    show 'The storage is in use. Returning to Bokheim...'
    sleep 3
    relaunch
fi
if ! start_export; then
    printf 'Could not share the storage\n'
    stop_export
    mount -t vfat -o noatime,nodiratime,shortname=mixed,utf8 "$PARTITION" "$ONBOARD"
    show 'The storage could not be shared. Returning to Bokheim...'
    sleep 3
    relaunch
fi

show 'Connected to computer

Eject the drive or unplug the cable to return to Bokheim.'
# The host ejecting the drive clears the shared file.
if [ -n "$CONFIGFS_GADGET" ]; then
    LUN_FILE="$CONFIGFS_GADGET/functions/mass_storage.0/lun.0/file"
else
    LUN_FILE=$(find /sys/devices -path '*lun*' -name file 2>/dev/null | head -n 1)
fi
printf 'Waiting for eject or unplug (lun file: %s)\n' "$LUN_FILE"
sleep 3
while cable_connected; do
    if [ -n "$LUN_FILE" ] && [ -z "$(cat "$LUN_FILE" 2>/dev/null)" ]; then
        printf 'The computer ejected the drive\n'
        break
    fi
    sleep 1
done

show 'Returning to Bokheim...'
stop_export
# An unplug without eject can leave the filesystem dirty.
dosfsck -a -w "$PARTITION" || dosfsck -a -w "$PARTITION" || printf 'Filesystem check reported errors\n'
mount -t vfat -o noatime,nodiratime,shortname=mixed,utf8 "$PARTITION" "$ONBOARD"
relaunch
