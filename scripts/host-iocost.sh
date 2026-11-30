#!/bin/sh
# Turn on the kernel's iocost controller for the disk under /, so cgroup
# io.weight is enforced. rtux sets the desktop slice's io.weight to 10x the
# apps'; without iocost that weight does nothing on a none/mq-deadline disk,
# and Ubuntu's kernel ships without io.latency.
#
# Runtime only: a reboot turns it off again. Nothing is written to /etc.
# Watch for the cost: if iocost's default model underrates the disk, total
# throughput drops and builds get slower. Measure before and after with
# `pressured status`, then undo if it hurts.
#
# Run with sudo.   Undo: sudo scripts/host-iocost.sh --undo
set -eu

[ "$(id -u)" -eq 0 ] || { echo "run with sudo" >&2; exit 1; }

QOS=/sys/fs/cgroup/io.cost.qos
[ -w "$QOS" ] || { echo "this kernel has no iocost ($QOS missing)" >&2; exit 1; }

# The whole disk under /, through dm-crypt and LVM: the last "disk" lsblk lists.
DEV=$(lsblk -nso MAJ:MIN,TYPE "$(findmnt -no SOURCE /)" | awk '$2=="disk"{d=$1} END{print d}')
[ -n "$DEV" ] || { echo "could not find the disk under /" >&2; exit 1; }

if [ "${1:-}" = "--undo" ]; then
    echo "$DEV enable=0" > "$QOS"
    echo "iocost off for $DEV."
    exit 0
fi

echo "$DEV enable=1" > "$QOS"
echo "iocost on for $DEV:"
grep "^$DEV " "$QOS" || true
echo "Undo now: sudo $0 --undo   (a reboot also undoes it)"
