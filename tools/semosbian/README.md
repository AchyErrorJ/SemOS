# SemOSbian dual-kernel ISO

`make-dual-kernel-iso.sh` creates a Debian netinst ISO that can install Debian
while preserving SemOS as a boot option. The ISO contains:

- the normal Debian installer kernel;
- the SemOS UEFI kernel image, staged under `/semos`;
- a `SemOS core` GRUB entry that chainloads SemOS without installing it;
- a preseeded installer entry that installs Debian, copies SemOS to the ESP,
  and adds a `SemOS core` entry to the installed system's GRUB menu.

The generated image is an ISOLINUX/El Torito hybrid, so it can boot through
both BIOS and UEFI. Ventoy can boot it directly like any other ISO.

## Build

Install the light tools dependency and use the existing Debian netinst ISO:

```sh
sudo apt install xorriso isolinux
bash tools/semosbian/make-dual-kernel-iso.sh
```

By default the script reads:

```text
/home/jeremieroy/Downloads/debian-13.8.0-amd64-netinst.iso
kernel-x86_64/target/x86_64-unknown-none/release/semantic-os-x86_64.img
``+
