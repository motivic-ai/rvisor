# Vivid host files

What a Linux worker image installs so that the Vivid monitor can restore a snapshot with part of
its memory missing. The monitor resolves the guest's first touch of a missing page through
`userfaultfd`, and a fault raised by KVM is a kernel-mode fault, which an unprivileged process may
only handle through a descriptor from `/dev/userfaultfd`. These files give that device to one
dedicated group. The host's `vm.unprivileged_userfaultfd` sysctl stays at 0 and no capability is
granted. Decision and evidence: issue #1911.

A restore of a fully resident snapshot needs none of this.

| file | installed as | what it does |
|---|---|---|
| `rvisor-vivid.sysusers.conf` | `/usr/lib/sysusers.d/rvisor-vivid.conf` | creates the system group and account `rvisor-vivid` (no home, no login shell) and adds the account to `kvm` |
| `70-rvisor-userfaultfd.rules` | `/etc/udev/rules.d/70-rvisor-userfaultfd.rules` | `/dev/userfaultfd` becomes `root:rvisor-vivid`, mode `0660` |
| `rvisor-vivid-monitor.sandbox.conf` | a drop-in of the unit that runs monitors, for example `/etc/systemd/system/<unit>.service.d/10-sandbox.conf` | the account, an empty capability set, and a device policy that allows `/dev/kvm` and `/dev/userfaultfd` only |

The sandbox fragment has no `ExecStart`: nothing in the repository starts the monitor as a unit
yet. It records the properties the device access was shown under, for the unit that will.

An image that carries the first two files says so in its manifest: `"host_features":
["vivid-userfaultfd"]` (`HostFeatures::VIVID_USERFAULTFD`). A manifest that claims the feature and
also sets `vm.unprivileged_userfaultfd` to anything but `0` is refused.

## Apply without a reboot

```sh
systemd-sysusers /usr/lib/sysusers.d/rvisor-vivid.conf
udevadm control --reload
udevadm trigger --action=change /dev/userfaultfd
udevadm settle
stat -c '%A %U:%G' /dev/userfaultfd   # crw-rw---- root:rvisor-vivid
```

## Undo

Remove the rule file and run `udevadm control --reload`. That alone leaves the device as it is:
udev does not take back an owner or mode it set. Either reboot, or `chown root:root
/dev/userfaultfd && chmod 0600 /dev/userfaultfd`. Then remove the sysusers file and delete the
account and group.

## What was shown, and what was not

Shown on one disposable x86-64 virtual machine (Ubuntu 24.04, kernel 6.8, systemd 255, nested
KVM), with the sysctl at 0: the missing-page tests of `rvisor-kernel-platform`
(`kvm_machine_x86_64`, filter `missing`), run from a unit whose only drop-in is the sandbox
fragment, with the account created by the sysusers file, are refused the descriptor while the
device is `root:root 0600` and fault real vCPUs through it once the rule has been applied; with
the same properties given to a transient unit, also after a reboot, and an account outside the
group is still refused.

Not shown: arm64, other kernels or distributions, a production image, and the monitor's own
start-up probe.
